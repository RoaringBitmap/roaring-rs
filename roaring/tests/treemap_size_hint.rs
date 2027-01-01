extern crate roaring;
use roaring::{RoaringBitmap, RoaringTreemap};

#[test]
fn full_partition() {
    fn check(mut iter: impl DoubleEndedIterator<Item = u64>) {
        let full = usize::try_from(1u64 << 32).ok();
        let max = u32::MAX as usize;
        assert_eq!(iter.size_hint(), (full.unwrap_or(usize::MAX), full));
        assert_eq!(iter.next_back(), Some(u32::MAX as u64));
        assert_eq!(iter.size_hint(), (max, Some(max)));
        assert_eq!(iter.next(), Some(0));
        assert_eq!(iter.size_hint(), (max - 1, Some(max - 1)));
    }

    let map = RoaringTreemap::from_bitmaps([(0, RoaringBitmap::full())]);
    check(map.iter());
    check(map.into_iter());
}

#[test]
fn full_partition_with_another_value() {
    let mut map = RoaringTreemap::from_bitmaps([(0, RoaringBitmap::full())]);
    map.insert(1u64 << 32);
    let mut iter = map.iter();
    assert_eq!(iter.next(), Some(0));
    // The front bitmap and the outer iterator each fit separately on 32-bit.
    let remaining = usize::try_from(1u64 << 32).ok();
    assert_eq!(iter.size_hint(), (remaining.unwrap_or(usize::MAX), remaining));
    assert_eq!(iter.next_back(), Some(1u64 << 32));
    assert_eq!(iter.size_hint(), (u32::MAX as usize, Some(u32::MAX as usize)));
}

#[test]
fn array() {
    let bitmap = (0..2000).collect::<RoaringTreemap>();
    let mut iter = bitmap.iter();
    assert_eq!((2000, Some(2000)), iter.size_hint());
    iter.by_ref().take(1000).for_each(drop);
    assert_eq!((1000, Some(1000)), iter.size_hint());
    iter.by_ref().for_each(drop);
    assert_eq!((0, Some(0)), iter.size_hint());
}

#[test]
fn bitmap() {
    let bitmap = (0..6000).collect::<RoaringTreemap>();
    let mut iter = bitmap.iter();
    assert_eq!((6000, Some(6000)), iter.size_hint());
    iter.by_ref().take(3000).for_each(drop);
    assert_eq!((3000, Some(3000)), iter.size_hint());
    iter.by_ref().for_each(drop);
    assert_eq!((0, Some(0)), iter.size_hint());
}

#[test]
fn arrays() {
    let bitmap = ((0..2000).chain(1_000_000..1_002_000).chain(2_000_000..2_001_000))
        .collect::<RoaringTreemap>();
    let mut iter = bitmap.iter();
    assert_eq!((5000, Some(5000)), iter.size_hint());
    iter.by_ref().take(3000).for_each(drop);
    assert_eq!((2000, Some(2000)), iter.size_hint());
    iter.by_ref().for_each(drop);
    assert_eq!((0, Some(0)), iter.size_hint());
}

#[test]
fn bitmaps() {
    let bitmap = ((0..6000).chain(1_000_000..1_012_000).chain(2_000_000..2_010_000))
        .collect::<RoaringTreemap>();
    let mut iter = bitmap.iter();
    assert_eq!((28000, Some(28000)), iter.size_hint());
    iter.by_ref().take(2000).for_each(drop);
    assert_eq!((26000, Some(26000)), iter.size_hint());
    iter.by_ref().take(5000).for_each(drop);
    assert_eq!((21000, Some(21000)), iter.size_hint());
    iter.by_ref().take(20000).for_each(drop);
    assert_eq!((1000, Some(1000)), iter.size_hint());
    iter.by_ref().for_each(drop);
    assert_eq!((0, Some(0)), iter.size_hint());
}
