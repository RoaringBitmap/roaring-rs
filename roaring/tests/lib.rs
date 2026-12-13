extern crate roaring;
use roaring::RoaringBitmap;

#[test]
fn smoke() {
    let mut bitmap = RoaringBitmap::new();
    assert_eq!(bitmap.len(), 0);
    assert!(bitmap.is_empty());
    bitmap.remove(0);
    assert_eq!(bitmap.len(), 0);
    assert!(bitmap.is_empty());
    bitmap.insert(1);
    assert!(bitmap.contains(1));
    assert_eq!(bitmap.len(), 1);
    assert!(!bitmap.is_empty());
    bitmap.insert(u32::MAX - 2);
    assert!(bitmap.contains(u32::MAX - 2));
    assert_eq!(bitmap.len(), 2);
    bitmap.insert(u32::MAX);
    assert!(bitmap.contains(u32::MAX));
    assert_eq!(bitmap.len(), 3);
    bitmap.insert(2);
    assert!(bitmap.contains(2));
    assert_eq!(bitmap.len(), 4);
    bitmap.remove(2);
    assert!(!bitmap.contains(2));
    assert_eq!(bitmap.len(), 3);
    assert!(!bitmap.contains(0));
    assert!(bitmap.contains(1));
    assert!(!bitmap.contains(100));
    assert!(bitmap.contains(u32::MAX - 2));
    assert!(!bitmap.contains(u32::MAX - 1));
    assert!(bitmap.contains(u32::MAX));
}

#[test]
fn remove_range() {
    let ranges = [0u32, 1, 63, 64, 65, 100, 4096 - 1, 4096, 4096 + 1, 65536 - 1, 65536, 65536 + 1];
    for (i, &a) in ranges.iter().enumerate() {
        for &b in &ranges[i..] {
            let mut bitmap = (0..=65536).collect::<RoaringBitmap>();
            assert_eq!(bitmap.remove_range(a..b), u64::from(b - a));
            assert_eq!(bitmap, (0..a).chain(b..=65536).collect::<RoaringBitmap>());
        }
    }
}

#[test]
#[allow(clippy::range_plus_one)] // remove_range needs an exclusive range
fn remove_range_array() {
    let mut bitmap = (0..1000).collect::<RoaringBitmap>();
    for i in 0..1000 {
        assert_eq!(bitmap.remove_range(i..i), 0);
        assert_eq!(bitmap.remove_range(i..i + 1), 1);
    }

    // insert 0, 2, 4, ..
    // remove [0, 2), [2, 4), ..
    let mut bitmap = (0..1000).map(|x| x * 2).collect::<RoaringBitmap>();
    for i in 0..1000 {
        assert_eq!(bitmap.remove_range(i * 2..(i + 1) * 2), 1);
    }

    // remove [0, 2), [2, 4), ..
    let mut bitmap = (0..1000).collect::<RoaringBitmap>();
    for i in 0..1000 / 2 {
        assert_eq!(bitmap.remove_range(i * 2..(i + 1) * 2), 2);
    }
}

#[test]
#[allow(clippy::range_plus_one)] // remove_range needs an exclusive range
fn remove_range_bitmap() {
    let mut bitmap = (0..4096 + 1000).collect::<RoaringBitmap>();
    for i in 0..1000 {
        assert_eq!(bitmap.remove_range(i..i), 0);
        assert_eq!(bitmap.remove_range(i..i + 1), 1);
    }

    // insert 0, 2, 4, ..
    // remove [0, 2), [2, 4), ..
    let mut bitmap = ((0..4096 + 1000).map(|x| x * 2)).collect::<RoaringBitmap>();
    for i in 0..1000 {
        assert_eq!(bitmap.remove_range(i * 2..(i + 1) * 2), 1);
    }

    // remove [0, 2), [2, 4), ..
    let mut bitmap = (0..4096 + 1000).collect::<RoaringBitmap>();
    for i in 0..1000 / 2 {
        assert_eq!(bitmap.remove_range(i * 2..(i + 1) * 2), 2);
    }

    // remove [1, 3), [3, 5), ..
    let mut bitmap = (0..4096 + 1000).collect::<RoaringBitmap>();
    for i in 0..1000 / 2 {
        assert_eq!(bitmap.remove_range(i * 2 + 1..(i + 1) * 2 + 1), 2);
    }
}

#[test]
fn to_bitmap() {
    let bitmap = (0..5000).collect::<RoaringBitmap>();
    assert_eq!(bitmap.len(), 5000);
    for i in 1..5000 {
        assert!(bitmap.contains(i));
    }
    assert!(!bitmap.contains(5001));
}

#[test]
fn to_array() {
    let mut bitmap = (0..5000).collect::<RoaringBitmap>();
    for i in 3000..5000 {
        bitmap.remove(i);
    }
    assert_eq!(bitmap.len(), 3000);
    for i in 0..3000 {
        assert!(bitmap.contains(i));
    }
    for i in 3000..5000 {
        assert!(!bitmap.contains(i));
    }
}

#[test]
fn optimize_array() {
    let mut bitmap = RoaringBitmap::from_iter(0..1000);
    assert!(bitmap.optimize());
    let mut bitmap = RoaringBitmap::from_iter(0..5000);
    assert!(bitmap.optimize());
}

#[test]
fn optimize_bitmap() {
    let mut bitmap = RoaringBitmap::from_iter(0..5000);
    assert!(bitmap.optimize());
}

#[test]
fn remove_run_compression() {
    let mut bitmap = RoaringBitmap::from_iter(0..5000);
    assert!(bitmap.optimize());
    assert!(bitmap.remove_run_compression());
}

#[test]
fn optimize_run() {
    let mut bitmap = RoaringBitmap::from_iter(0..1000);
    assert!(bitmap.optimize());
    // Calling optimize a second time should return false as no changes will be made
    assert!(!bitmap.optimize());
}

#[test]
fn optimize_small_array_picks_smaller_store() {
    // Every length and run count up to 40 values, which crosses from the scalar count for short
    // arrays to the SIMD one and includes each tie where both stores are the same size.
    for len in 1..=40u32 {
        for runs in 1..=len {
            let mut values = Vec::new();
            let mut next = 0;
            for run in 0..runs {
                let run_len = len / runs + u32::from(run < len % runs);
                values.extend(next..next + run_len);
                next += run_len + 1;
            }
            let expect_run = 2 + 4 * runs < 2 * len;

            let mut bitmap = RoaringBitmap::from_sorted_iter(values.iter().copied()).unwrap();
            assert_eq!(bitmap.optimize(), expect_run, "len {len}, runs {runs}");
            let stats = bitmap.statistics();
            assert_eq!(stats.n_run_containers, u32::from(expect_run), "len {len}, runs {runs}");
            assert_eq!(stats.n_array_containers, u32::from(!expect_run), "len {len}, runs {runs}");
            assert!(bitmap.iter().eq(values.iter().copied()), "len {len}, runs {runs}");
        }
    }
}

#[test]
fn optimize_bitmap_picks_smaller_store() {
    // Runs of 3 values keep the container a bitmap, and around 2047 runs a run store stops being
    // smaller than its 8 KiB.
    for runs in 2040..=2056u32 {
        let mut bitmap: RoaringBitmap = (0..runs).flat_map(|run| run * 5..run * 5 + 3).collect();
        assert_eq!(bitmap.statistics().n_bitset_containers, 1);
        let expect_run = 2 + 4 * runs < 8192;
        assert_eq!(bitmap.optimize(), expect_run, "runs {runs}");
        let stats = bitmap.statistics();
        assert_eq!(stats.n_run_containers, u32::from(expect_run), "runs {runs}");
        assert_eq!(stats.n_bitset_containers, u32::from(!expect_run), "runs {runs}");
        assert_eq!(bitmap.len(), u64::from(3 * runs));
    }
}

#[test]
fn statistics_array_count_remains_u32() {
    let bitmap = RoaringBitmap::from_iter([1, 2, 65_536]);
    let stats = bitmap.statistics();
    let count: u32 = stats.n_values_array_containers;
    assert_eq!(stats.n_array_containers, 2);
    assert_eq!(count, 3);
}

#[test]
fn statistics_full_run() {
    let stats = RoaringBitmap::full().statistics();
    let expected: u64 = 1 << 32;
    assert_eq!(stats.cardinality, expected);
    assert_eq!(stats.n_values_run_containers, expected);
}

#[test]
fn statistics_bitset_bytes() {
    let bitmap = RoaringBitmap::from_iter((0..10_000).map(|v| v * 2));
    let stats = bitmap.statistics();
    assert_eq!(stats.n_bitset_containers, 1);
    assert_eq!(stats.n_bytes_bitset_containers, 8192);
}
