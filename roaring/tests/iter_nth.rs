use proptest::arbitrary::any;
use proptest::collection::btree_set;
use proptest::proptest;

use roaring::RoaringBitmap;

proptest! {
    #[test]
    fn nth_back(values in btree_set(any::<u32>(), ..=10_000), nth in 0..10_005usize) {
        let bitmap = RoaringBitmap::from_sorted_iter(values.iter().cloned()).unwrap();
        let mut iter = bitmap.iter();
        let mut into_iter = bitmap.clone().into_iter();
        let mut val_iter = values.into_iter();

        let expected = val_iter.nth_back(nth);
        assert_eq!(expected, iter.nth_back(nth));
        assert_eq!(expected, into_iter.nth_back(nth));

        let expected_next_back = val_iter.next_back();
        assert_eq!(expected_next_back, iter.next_back());
        assert_eq!(expected_next_back, into_iter.next_back());

        let expected_next = val_iter.next();
        assert_eq!(expected_next, iter.next());
        assert_eq!(expected_next, into_iter.next());
    }
}

#[test]
fn nth_and_nth_back_mixed_containers() {
    // Build a bitmap with Array (key 0), Bitmap (key 1), and Run (key 2) containers
    let mut bitmap = RoaringBitmap::new();
    // Key 0: Array container (500 elements)
    for i in (0..1000u32).step_by(2) {
        bitmap.insert(i);
    }
    // Key 1: Bitmap container (32,768 elements, non-run-compressible)
    for i in (0..65_536u32).step_by(2) {
        bitmap.insert((1 << 16) + i);
    }
    // Key 2: Run container (multiple runs)
    bitmap.insert_range(((2 << 16) + 10)..=((2 << 16) + 5000));
    bitmap.insert_range(((2 << 16) + 10_000)..=((2 << 16) + 60_000));
    bitmap.optimize();

    let expected: Vec<u32> = bitmap.iter().collect();

    // Consecutive nth across container boundaries
    for step in [0usize, 1, 7, 100, 1000, 10_000] {
        let mut it = bitmap.iter();
        let mut into_it = bitmap.clone().into_iter();
        let mut exp = expected.iter().copied();
        loop {
            let e = exp.nth(step);
            assert_eq!(it.nth(step), e);
            assert_eq!(into_it.nth(step), e);
            assert_eq!(it.len(), exp.len());
            assert_eq!(into_it.len(), exp.len());
            if e.is_none() {
                break;
            }
        }
    }

    // Consecutive nth_back across container boundaries
    for step in [0usize, 1, 7, 100, 1000, 10_000] {
        let mut it = bitmap.iter();
        let mut into_it = bitmap.clone().into_iter();
        let mut exp = expected.iter().copied();
        loop {
            let e = exp.nth_back(step);
            assert_eq!(it.nth_back(step), e);
            assert_eq!(into_it.nth_back(step), e);
            assert_eq!(it.len(), exp.len());
            assert_eq!(into_it.len(), exp.len());
            if e.is_none() {
                break;
            }
        }
    }

    // Interleaved nth and nth_back crossing containers and meeting in the middle
    let mut it = bitmap.iter();
    let mut into_it = bitmap.clone().into_iter();
    let mut exp = expected.iter().copied();
    for step in [100usize, 500, 5000, 15_000, 1000, 50, 0] {
        let ef = exp.nth(step);
        assert_eq!(it.nth(step), ef);
        assert_eq!(into_it.nth(step), ef);
        let eb = exp.nth_back(step);
        assert_eq!(it.nth_back(step), eb);
        assert_eq!(into_it.nth_back(step), eb);
    }
    assert!(it.eq(exp.clone()));
    assert!(into_it.eq(exp));

    // Exhaustion past end
    let mut it = bitmap.iter();
    assert_eq!(it.nth(usize::MAX), None);
    assert_eq!(it.len(), 0);
    assert_eq!(it.next(), None);
    assert_eq!(it.next_back(), None);

    let mut it = bitmap.iter();
    assert_eq!(it.nth_back(usize::MAX), None);
    assert_eq!(it.len(), 0);
    assert_eq!(it.next(), None);
    assert_eq!(it.next_back(), None);
}
