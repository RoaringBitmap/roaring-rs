use core::borrow::Borrow;
use core::cmp::Ordering;
use core::fmt::{Display, Formatter};
use core::iter;
use core::mem::size_of;
use core::ops::{
    BitAnd, BitAndAssign, BitOr, BitOrAssign, BitXor, BitXorAssign, RangeInclusive, SubAssign,
};

use crate::bitmap::util;
use crate::level;

use super::{ArrayStore, Interval};

#[cfg(not(feature = "std"))]
use alloc::boxed::Box;
#[cfg(not(feature = "std"))]
use alloc::vec::Vec;
use core::mem;
use fearless_simd::{dispatch, u16x32, u64x8, u8x64, Bytes, Simd, SimdBase, SimdInt, SimdIntWiden};

pub const BITMAP_LENGTH: usize = 1024;
pub const BITMAP_BYTES: usize = BITMAP_LENGTH * 8;

#[derive(Clone)]
pub struct BitmapStore {
    len: u64,
    bits: Box<[u64; BITMAP_LENGTH]>,
    /// Index of the highest word that may be non-zero; all words after it are zero.
    /// Could be too high but never too low.
    h: usize,
}

// Ignores `h`: it is only a hint.
impl PartialEq for BitmapStore {
    fn eq(&self, other: &Self) -> bool {
        self.len == other.len && self.bits == other.bits
    }
}

impl Eq for BitmapStore {}

impl BitmapStore {
    pub fn new() -> BitmapStore {
        BitmapStore { len: 0, bits: Box::new([0; BITMAP_LENGTH]), h: 0 }
    }

    pub fn try_from(len: u64, bits: Box<[u64; BITMAP_LENGTH]>) -> Result<BitmapStore, Error> {
        let actual_len = dispatch!(level(), simd => count_bits(simd, &bits));
        if len != actual_len {
            Err(Error { kind: ErrorKind::Cardinality { expected: len, actual: actual_len } })
        } else {
            // Last non-zero word.
            let h = bits.iter().rposition(|&w| w != 0).unwrap_or(0);
            Ok(BitmapStore { len, bits, h })
        }
    }

    pub fn from_lsb0_bytes_unchecked(bytes: &[u8], byte_offset: usize, bits_set: u64) -> Self {
        const BITMAP_BYTES: usize = BITMAP_LENGTH * size_of::<u64>();
        assert!(byte_offset.checked_add(bytes.len()).is_some_and(|sum| sum <= BITMAP_BYTES));

        // If we know we're writing the full bitmap, we can avoid the initial memset to 0
        let mut bits = if bytes.len() == BITMAP_BYTES {
            debug_assert_eq!(byte_offset, 0); // Must be true from the above assert

            // Safety: We've checked that the length is correct, and we use an unaligned load in case
            //         the bytes are not 8 byte aligned.
            // The optimizer can see through this, and avoid the double copy to copy directly into
            // the allocated box from bytes with memcpy
            let bytes_as_words =
                unsafe { bytes.as_ptr().cast::<[u64; BITMAP_LENGTH]>().read_unaligned() };
            Box::new(bytes_as_words)
        } else {
            let mut bits = Box::new([0u64; BITMAP_LENGTH]);
            // Safety: It's safe to reinterpret u64s as u8s because u8 has less alignment requirements,
            // and has no padding/uninitialized data.
            let dst = unsafe {
                core::slice::from_raw_parts_mut(bits.as_mut_ptr().cast::<u8>(), BITMAP_BYTES)
            };
            let dst = &mut dst[byte_offset..][..bytes.len()];
            dst.copy_from_slice(bytes);
            bits
        };

        if !cfg!(target_endian = "little") {
            // Convert all words we touched (even partially) to little-endian
            let start_word = byte_offset / size_of::<u64>();
            let end_word = (byte_offset + bytes.len()).div_ceil(size_of::<u64>());

            // The 0th byte is the least significant byte, so we've written the bytes in little-endian
            for word in &mut bits[start_word..end_word] {
                *word = u64::from_le(*word);
            }
        }

        Self::from_unchecked(bits_set, bits)
    }

    ///
    /// Create a new BitmapStore from a given len and bits array
    /// It is up to the caller to ensure len == cardinality of bits
    /// Favor `try_from` for cases in which this invariants should be checked
    ///
    /// # Panics
    ///
    /// When debug_assertions are enabled and the above invariant is not met
    pub fn from_unchecked(len: u64, bits: Box<[u64; BITMAP_LENGTH]>) -> BitmapStore {
        if cfg!(debug_assertions) {
            BitmapStore::try_from(len, bits).unwrap()
        } else {
            let h = bits.iter().rposition(|&w| w != 0).unwrap_or(0);
            BitmapStore { len, bits, h }
        }
    }

    #[inline]
    pub fn insert(&mut self, index: u16) -> bool {
        let (key, bit) = (key(index), bit(index));
        let old_w = self.bits[key];
        let new_w = old_w | (1 << bit);
        let inserted = (old_w ^ new_w) >> bit; // 1 or 0
        self.bits[key] = new_w;
        self.len += inserted;
        self.h = self.h.max(key);
        inserted != 0
    }

    pub fn insert_range(&mut self, range: RangeInclusive<u16>) -> u64 {
        let start = *range.start();
        let end = *range.end();

        let (start_key, start_bit) = (key(start), bit(start));
        let (end_key, end_bit) = (key(end), bit(end));

        // MSB > start_bit > end_bit > LSB
        if start_key == end_key {
            // Set the end_bit -> LSB to 1
            let mut mask = if end_bit == 63 { u64::MAX } else { (1 << (end_bit + 1)) - 1 };
            // Set MSB -> start_bit to 1
            mask &= !((1 << start_bit) - 1);

            let existed = (self.bits[start_key] & mask).count_ones();
            self.bits[start_key] |= mask;

            let inserted = u64::from(end - start + 1) - u64::from(existed);
            self.len += inserted;
            self.h = self.h.max(end_key);
            return inserted;
        }

        // Mask off the left-most bits (MSB -> start_bit)
        let mask = !((1 << start_bit) - 1);

        // Keep track of the number of bits that were already set to
        // return how many new bits were set later
        let mut existed = (self.bits[start_key] & mask).count_ones();

        self.bits[start_key] |= mask;

        // Set the full blocks, tracking the number of set bits
        for i in (start_key + 1)..end_key {
            existed += self.bits[i].count_ones();
            self.bits[i] = u64::MAX;
        }

        // Set the end bits in the last chunk (MSB -> end_bit)
        let mask = if end_bit == 63 { u64::MAX } else { (1 << (end_bit + 1)) - 1 };
        existed += (self.bits[end_key] & mask).count_ones();
        self.bits[end_key] |= mask;

        let inserted = end as u64 - start as u64 + 1 - existed as u64;
        self.len += inserted;
        self.h = self.h.max(end_key);
        inserted
    }

    pub fn push(&mut self, index: u16) -> bool {
        if self.max().is_none_or(|max| max < index) {
            self.insert(index);
            true
        } else {
            false
        }
    }

    ///
    /// Pushes `index` at the end of the store.
    /// It is up to the caller to have validated index > self.max()
    ///
    /// # Panics
    ///
    /// If debug_assertions enabled and index is > self.max()
    pub(crate) fn push_unchecked(&mut self, index: u16) {
        if cfg!(debug_assertions) {
            if let Some(max) = self.max() {
                assert!(index > max, "store max >= index")
            }
        }
        self.insert(index);
    }

    pub fn remove(&mut self, index: u16) -> bool {
        let (key, bit) = (key(index), bit(index));
        let old_w = self.bits[key];
        let new_w = old_w & !(1 << bit);
        let removed = (old_w ^ new_w) >> bit; // 0 or 1
        self.bits[key] = new_w;
        self.len -= removed;
        removed != 0
    }

    pub fn remove_range(&mut self, range: RangeInclusive<u16>) -> u64 {
        // Values above the last bit of word `h` are all absent.
        let top = (self.h * 64 + 63) as u16;
        let start = *range.start();
        if start > top {
            return 0;
        }
        let end = (*range.end()).min(top);

        let (start_key, start_bit) = (key(start), bit(start));
        let (end_key, end_bit) = (key(end), bit(end));

        let removed = if start_key == end_key {
            let mask = (u64::MAX << start_bit) & (u64::MAX >> (63 - end_bit));
            let removed = (self.bits[start_key] & mask).count_ones();
            self.bits[start_key] &= !mask;
            removed
        } else {
            let mut removed = 0;
            // start key bits
            removed += (self.bits[start_key] & (u64::MAX << start_bit)).count_ones();
            self.bits[start_key] &= !(u64::MAX << start_bit);
            // counts bits in between
            for word in &self.bits[start_key + 1..end_key] {
                removed += word.count_ones();
                // When popcnt is available zeroing in this loop is faster,
                // but we opt to perform reasonably on most cpus by zeroing after.
                // By doing that the compiler uses simd to count ones.
            }
            // do zeroing outside the loop
            for word in &mut self.bits[start_key + 1..end_key] {
                *word = 0;
            }
            // end key bits
            removed += (self.bits[end_key] & (u64::MAX >> (63 - end_bit))).count_ones();
            self.bits[end_key] &= !(u64::MAX >> (63 - end_bit));
            removed
        };
        let removed = u64::from(removed);
        self.len -= removed;
        if end == top {
            self.h =
                if self.bits[start_key] == 0 { start_key.saturating_sub(1) } else { start_key };
        }
        removed
    }

    pub fn contains(&self, index: u16) -> bool {
        self.bits[key(index)] & (1 << bit(index)) != 0
    }

    pub fn contains_range(&self, range: RangeInclusive<u16>) -> bool {
        let start = *range.start();
        let end = *range.end();
        if self.len() < u64::from(end - start) + 1 {
            return false;
        }

        let (start_i, start_bit) = (key(start), bit(start));
        let (end_i, end_bit) = (key(end), bit(end));

        // Create a mask to exclude the first `start_bit` bits
        // e.g. if we start at bit index 1, this will create a mask which includes all but the bit
        // at index 0.
        let start_mask = !((1 << start_bit) - 1);
        // We want to create a mask which includes the end_bit, so we create a mask of
        // `end_bit + 1` bits. `end_bit` will be between [0, 63], so we create a mask including
        // between [1, 64] bits. For example, if the last bit is the 0th bit, we make a mask with
        // only the 0th bit set (one bit).
        let end_mask = (!0) >> (64 - (end_bit + 1));

        match &self.bits[start_i..=end_i] {
            [] => unreachable!(),
            &[word] => word & (start_mask & end_mask) == (start_mask & end_mask),
            &[first, ref rest @ .., last] => {
                (first & start_mask) == start_mask
                    && rest.iter().all(|&word| word == !0)
                    && (last & end_mask) == end_mask
            }
        }
    }

    pub fn is_disjoint(&self, other: &BitmapStore) -> bool {
        let h = self.h.min(other.h);
        self.bits[..=h].iter().zip(other.bits[..=h].iter()).all(|(&i1, &i2)| (i1 & i2) == 0)
    }

    pub fn is_subset(&self, other: &Self) -> bool {
        let h = self.h;
        self.bits[..=h].iter().zip(other.bits[..=h].iter()).all(|(&i1, &i2)| (i1 & i2) == i1)
    }

    pub(crate) fn to_array_store(&self) -> ArrayStore {
        let mut vec = Vec::with_capacity(self.len as usize);
        for (index, mut bit) in self.bits.iter().cloned().enumerate() {
            while bit != 0 {
                vec.push((u64::trailing_zeros(bit) + (64 * index as u32)) as u16);
                bit &= bit - 1;
            }
        }
        ArrayStore::from_vec_unchecked(vec)
    }

    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Returns the number of runs of consecutive set bits.
    ///
    /// Counting may stop early once the count exceeds `limit`: a result greater than `limit` is only
    /// a lower bound on the number of runs, while a result of at most `limit` is exact.
    pub fn count_runs_up_to(&self, limit: u64) -> u64 {
        dispatch!(level(), simd => count_runs_up_to_impl(simd, &self.bits, limit))
    }

    pub fn min(&self) -> Option<u16> {
        self.bits
            .iter()
            .enumerate()
            .find(|&(_, &bit)| bit != 0)
            .map(|(index, bit)| (index * 64 + (bit.trailing_zeros() as usize)) as u16)
    }

    #[inline]
    pub fn max(&self) -> Option<u16> {
        // Skip the zero words after `h`.
        self.bits[..=self.h]
            .iter()
            .enumerate()
            .rev()
            .find(|&(_, &bit)| bit != 0)
            .map(|(index, bit)| (index * 64 + (63 - bit.leading_zeros() as usize)) as u16)
    }

    pub fn rank(&self, index: u16) -> u64 {
        let (key, bit) = (key(index), bit(index));

        self.bits[..key].iter().map(|v| v.count_ones() as u64).sum::<u64>()
            + (self.bits[key] << (63 - bit)).count_ones() as u64
    }

    pub fn select(&self, n: u16) -> Option<u16> {
        let mut n = n as u64;

        for (key, value) in self.bits.iter().cloned().enumerate() {
            let len = value.count_ones() as u64;
            if n < len {
                let index = select(value, n);
                return Some((64 * key as u64 + index) as u16);
            }
            n -= len;
        }

        None
    }

    pub fn intersection_len_bitmap(&self, other: &BitmapStore) -> u64 {
        let h = self.h.min(other.h);
        self.bits[..=h]
            .iter()
            .zip(other.bits[..=h].iter())
            .map(|(&a, &b)| u64::from((a & b).count_ones()))
            .sum()
    }

    pub(crate) fn intersection_len_interval(&self, interval: &Interval) -> u64 {
        if interval.is_full() {
            return self.len();
        }
        let (start_id, start_bit) = (key(interval.start()), bit(interval.start()));
        let (end_id, end_bit) = (key(interval.end()), bit(interval.end()));
        let mut amount: u64 = 0;
        for (i, mut cur_bit) in self.bits[start_id..=end_id].iter().copied().enumerate() {
            if i == 0 {
                cur_bit &= u64::MAX << start_bit;
            }
            if i == end_id - start_id {
                cur_bit &= u64::MAX >> (64 - end_bit - 1);
            }
            amount += u64::from(cur_bit.count_ones());
        }
        amount
    }

    pub(crate) fn intersection_len_array(&self, other: &ArrayStore) -> u64 {
        other
            .iter()
            .map(|&index| {
                let (key, bit) = (key(index), bit(index));
                let old_w = self.bits[key];
                let new_w = old_w & (1 << bit);
                new_w >> bit
            })
            .sum::<u64>()
    }

    pub fn iter(&self) -> BitmapIter<&[u64; BITMAP_LENGTH]> {
        BitmapIter::new(&self.bits, self.h)
    }

    pub fn into_iter(self) -> BitmapIter<Box<[u64; BITMAP_LENGTH]>> {
        BitmapIter::new(self.bits, self.h)
    }

    pub fn as_array(&self) -> &[u64; BITMAP_LENGTH] {
        &self.bits
    }

    pub fn clear(&mut self) {
        self.bits.fill(0);
        self.len = 0;
        self.h = 0;
    }

    /// Set N bits that are currently 1 bit from the lower bit to 0.
    pub fn remove_smallest(&mut self, mut clear_bits: u64) {
        if self.len() < clear_bits {
            self.clear();
            return;
        }
        self.len -= clear_bits;
        for word in self.bits.iter_mut() {
            let count = word.count_ones() as u64;
            if clear_bits < count {
                for _ in 0..clear_bits {
                    *word = *word & (*word - 1);
                }
                return;
            }
            *word = 0;
            clear_bits -= count;
            if clear_bits == 0 {
                return;
            }
        }
    }

    /// Retains only the elements specified by the predicate.
    pub fn retain(&mut self, mut f: impl FnMut(u16) -> bool) {
        let mut new_len = 0u64;
        let mut new_h = 0;
        for (key, word) in self.bits[..=self.h].iter_mut().enumerate() {
            let mut new_word = 0u64;
            let mut remaining = *word;
            while remaining != 0 {
                let bit = remaining.trailing_zeros();
                let index = (key as u16) * 64 + bit as u16;
                if f(index) {
                    new_word |= 1 << bit;
                    new_len += 1;
                }
                // Clear this bit
                remaining &= remaining - 1;
            }
            *word = new_word;
            if new_word != 0 {
                new_h = key;
            }
        }
        self.len = new_len;
        self.h = new_h;
    }

    /// Set N bits that are currently 1 bit from the lower bit to 0.
    pub fn remove_biggest(&mut self, mut clear_bits: u64) {
        if self.len() < clear_bits {
            self.clear();
            return;
        }
        self.len -= clear_bits;
        for (key, word) in self.bits[0..=self.h].iter_mut().enumerate().rev() {
            let count = word.count_ones() as u64;
            if clear_bits < count {
                for _ in 0..clear_bits {
                    *word &= !(1 << (63 - word.leading_zeros()));
                }
                self.h = key;
                return;
            }
            *word = 0;
            clear_bits -= count;
            if clear_bits == 0 {
                self.h = key.saturating_sub(1);
                return;
            }
        }
    }

    pub(crate) fn internal_validate(&self) -> Result<(), &'static str> {
        let expected_len: u64 = self.bits.iter().map(|bits| u64::from(bits.count_ones())).sum();
        if self.len != expected_len {
            return Err("bitmap cardinality is incorrect");
        }
        if self.len <= super::ARRAY_LIMIT {
            return Err("cardinality is too small for a bitmap container");
        }
        let Some(words_after_h) = self.bits.get(self.h + 1..) else {
            return Err("bitmap highest word index is out of bounds");
        };
        for &word in words_after_h {
            if word != 0 {
                return Err("bitmap has a non-zero word after its highest word index");
            }
        }
        Ok(())
    }
}

/// A bitwise carry-save adder
///
/// Treats each item as a collection of one bit lanes, adds the lanes together (maximum of 3 total)
/// Returns the high cary bits, stores the low bits back into the first argument.
///
/// The sum of the popcount of a, b, and c is equal 2*popcount(res.0) + popcount(res.1)
#[inline(always)]
fn csa<S: Simd, V: SimdInt<S>>(a: &mut V, b: V, c: V) -> V {
    let u = *a ^ b;
    let carry = (*a & b) | (u & c);
    *a = u ^ c;
    carry
}

#[inline(always)]
fn harley_seal_popcount<S: Simd>(simd: S, bits: &[u64; BITMAP_LENGTH]) -> u64 {
    let [mut ones, mut twos, mut fours, mut eights] = [S::u64s::splat(simd, 0); _];
    let mut total = S::u64s::splat(simd, 0);
    let mut mega_chunks = bits.chunks_exact(16 * S::u64s::LEN);
    for mega_chunk in &mut mega_chunks {
        let chunks = mega_chunk.chunks_exact(S::u64s::LEN);
        assert!(chunks.remainder().is_empty());
        let mut chunks = chunks.map(|chunk| S::u64s::from_slice(simd, chunk));

        let twos_a = csa(&mut ones, chunks.next().unwrap(), chunks.next().unwrap());
        let twos_b = csa(&mut ones, chunks.next().unwrap(), chunks.next().unwrap());
        let fours_a = csa(&mut twos, twos_a, twos_b);

        let twos_a = csa(&mut ones, chunks.next().unwrap(), chunks.next().unwrap());
        let twos_b = csa(&mut ones, chunks.next().unwrap(), chunks.next().unwrap());
        let fours_b = csa(&mut twos, twos_a, twos_b);
        let eights_a = csa(&mut fours, fours_a, fours_b);

        let twos_a = csa(&mut ones, chunks.next().unwrap(), chunks.next().unwrap());
        let twos_b = csa(&mut ones, chunks.next().unwrap(), chunks.next().unwrap());
        let fours_a = csa(&mut twos, twos_a, twos_b);

        let twos_a = csa(&mut ones, chunks.next().unwrap(), chunks.next().unwrap());
        let twos_b = csa(&mut ones, chunks.next().unwrap(), chunks.next().unwrap());
        let fours_b = csa(&mut twos, twos_a, twos_b);
        let eights_b = csa(&mut fours, fours_a, fours_b);
        let sixteens = csa(&mut eights, eights_a, eights_b);

        total += sixteens.count_ones();
    }

    total <<= 4;
    total += eights.count_ones() << 3;
    total += fours.count_ones() << 2;
    total += twos.count_ones() << 1;
    total += ones.count_ones();

    let mut chunks = mega_chunks.remainder().chunks_exact(S::u64s::LEN);
    for chunk in &mut chunks {
        total += S::u64s::from_slice(simd, chunk).count_ones();
    }

    let mut total = total.reduce_sum();
    for word in chunks.remainder() {
        total += u64::from(word.count_ones());
    }
    total
}

#[inline(always)]
fn native_popcount<S: Simd>(simd: S, bits: &[u64; BITMAP_LENGTH]) -> u64 {
    let mut total_acc = u16x32::splat(simd, 0);
    let (chunks, []) = bits.as_chunks() else { unreachable!() };
    for chunk in chunks {
        let u16s: u16x32<S> = u64x8::load_array_ref(simd, chunk).bitcast();
        total_acc += u16s.count_ones();
    }
    u64::from(total_acc.pairwise_widening_add().reduce_sum())
}

#[inline(always)]
fn count_bits<S: Simd>(simd: S, bits: &[u64; BITMAP_LENGTH]) -> u64 {
    #[allow(unused_mut, unused_assignments)]
    let mut fast_native_popcount = false;
    #[cfg(target_arch = "aarch64")]
    {
        fast_native_popcount = simd.level().as_neon().is_some();
    }
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        fast_native_popcount = simd.level().as_avx512().is_some();
    }
    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    {
        fast_native_popcount = simd.level().as_wasm_simd128().is_some();
    }
    if fast_native_popcount {
        return native_popcount(simd, bits);
    }
    harley_seal_popcount(simd, bits)
}

/// Returns the bits of `cur` that start a run, where each lane of `prev` is the word before the
/// same lane of `cur`.
#[inline(always)]
fn run_start_bits<S: Simd>(cur: u64x8<S>, prev: u64x8<S>) -> u64x8<S> {
    cur & !((cur << 1) | (prev >> 63))
}

/// Returns how many bits of `cur` start a run, where `prev[i]` is the word before `cur[i]`.
///
/// The scalar counterpart of [`run_start_bits`].
#[inline]
fn count_run_starts_scalar(cur: &[u64], prev: &[u64]) -> u64 {
    debug_assert_eq!(cur.len(), prev.len());
    let mut starts = 0;
    for (&cur, &prev) in iter::zip(cur, prev) {
        starts += u64::from((cur & !((cur << 1) | (prev >> 63))).count_ones());
    }
    starts
}

// Loading `prev` one word behind `cur` carries the top bit of each word into the next without
// any state between vectors.
#[inline(always)]
fn count_runs_up_to_impl<S: Simd>(simd: S, bits: &[u64; BITMAP_LENGTH], limit: u64) -> u64 {
    const BATCH_LEN: usize = 64;

    let cur = &bits[1..];
    let prev = &bits[..cur.len()];

    let lanes = u64x8::<S>::LEN;
    let (cur, cur_tail) = cur.split_at(cur.len() / lanes * lanes);
    let (prev, prev_tail) = prev.split_at(cur.len());
    // No run continues into the first word.
    let mut runs = count_run_starts_scalar(&bits[..1], &[0]);

    // Otherwise the inner `chunks_exact` would skip words.
    const { assert!(BATCH_LEN.is_multiple_of(u64x8::<S>::LEN)) };
    let batches = iter::zip(cur.chunks(BATCH_LEN), prev.chunks(BATCH_LEN));
    for (cur_batch, prev_batch) in batches {
        let mut byte_run_starts = u8x64::splat(simd, 0);
        let chunks = iter::zip(cur_batch.chunks_exact(lanes), prev_batch.chunks_exact(lanes));
        for (cur_chunk, prev_chunk) in chunks {
            let cur_chunk = u64x8::from_slice(simd, cur_chunk);
            let prev_chunk = u64x8::from_slice(simd, prev_chunk);
            byte_run_starts += run_start_bits(cur_chunk, prev_chunk).to_bytes().count_ones();
        }
        // Run starts are never adjacent, so each byte lane gains at most 4 per chunk.
        const { assert!(4 * (BATCH_LEN / u64x8::<S>::LEN) <= u8::MAX as usize) };
        let byte_run_starts = byte_run_starts.pairwise_widening_add().pairwise_widening_add();
        runs += u64::from(byte_run_starts.reduce_sum());
        if runs > limit {
            return runs;
        }
    }
    runs + count_run_starts_scalar(cur_tail, prev_tail)
}

// this can be done in 3 instructions on x86-64 with bmi2 with: tzcnt(pdep(1 << rank, value))
// if n > value.count_ones() this method returns 64
fn select(mut value: u64, n: u64) -> u64 {
    // reset n of the least significant bits
    for _ in 0..n {
        value &= value - 1;
    }
    value.trailing_zeros() as u64
}

impl Default for BitmapStore {
    fn default() -> Self {
        BitmapStore::new()
    }
}

#[derive(Debug)]
pub struct Error {
    kind: ErrorKind,
}

#[derive(Debug)]
pub enum ErrorKind {
    Cardinality { expected: u64, actual: u64 },
}

impl Display for Error {
    fn fmt(&self, f: &mut Formatter<'_>) -> core::fmt::Result {
        match self.kind {
            ErrorKind::Cardinality { expected, actual } => {
                write!(f, "Expected cardinality was {expected} but was {actual}")
            }
        }
    }
}

#[cfg(feature = "std")]
impl std::error::Error for Error {}

#[derive(Clone)]
pub struct BitmapIter<B: Borrow<[u64; BITMAP_LENGTH]>> {
    key: u16,
    value: u64,
    key_back: u16,
    // If key_back <= key, current back value is actually in `value`
    value_back: u64,
    bits: B,
}

impl<B: Borrow<[u64; BITMAP_LENGTH]>> BitmapIter<B> {
    /// All words of `bits` after `h` must be zero.
    fn new(bits: B, h: usize) -> BitmapIter<B> {
        BitmapIter {
            key: 0,
            value: bits.borrow()[0],
            key_back: h as u16,
            value_back: bits.borrow()[h],
            bits,
        }
    }

    /// Advance the iterator to the first value greater than or equal to `n`.
    pub(crate) fn advance_to(&mut self, index: u16) {
        let new_key = key(index) as u16;
        let value = match new_key.cmp(&self.key) {
            Ordering::Less => return,
            Ordering::Equal => self.value,
            Ordering::Greater => {
                let bits = self.bits.borrow();
                let cmp = new_key.cmp(&self.key_back);
                // Match arms can be reordered, this ordering is perf sensitive
                if cmp == Ordering::Less {
                    // new_key is > self.key, < self.key_back, so it must be in bounds
                    unsafe { *bits.get_unchecked(new_key as usize) }
                } else if cmp == Ordering::Equal {
                    self.value_back
                } else {
                    // New key is greater than original key and key_back, this iterator is now empty
                    self.key = self.key_back;
                    self.value = 0;
                    self.value_back = 0;
                    return;
                }
            }
        };
        let bit = bit(index);
        let low_bits = (1 << bit) - 1;

        self.key = new_key;
        self.value = value & !low_bits;
    }

    /// Advance the back of iterator to the first value less than or equal to `n`.
    pub(crate) fn advance_back_to(&mut self, index: u16) {
        let new_key = key(index) as u16;
        let (value, dst) = match new_key.cmp(&self.key_back) {
            Ordering::Greater => return,
            Ordering::Equal => {
                let dst =
                    if self.key_back <= self.key { &mut self.value } else { &mut self.value_back };
                (*dst, dst)
            }
            Ordering::Less => {
                let bits = self.bits.borrow();
                let cmp = new_key.cmp(&self.key);
                // Match arms can be reordered, this ordering is perf sensitive
                if cmp == Ordering::Greater {
                    // new_key is > self.key, < self.key_back, so it must be in bounds
                    let value = unsafe { *bits.get_unchecked(new_key as usize) };
                    (value, &mut self.value_back)
                } else if cmp == Ordering::Equal {
                    (self.value, &mut self.value)
                } else {
                    // New key is less than original key and key_back, this iterator is now empty
                    self.key_back = self.key;
                    self.value = 0;
                    self.value_back = 0;
                    return;
                }
            }
        };
        let bit = bit(index);
        let low_bits = u64::MAX >> (64 - bit - 1);

        self.key_back = new_key;
        *dst = value & low_bits;
    }

    pub(crate) fn next_range(&mut self) -> Option<RangeInclusive<u16>> {
        let value = *advance_to_next_nonzero_word(
            &mut self.key,
            &mut self.value,
            self.bits.borrow(),
            &mut self.key_back,
            &mut self.value_back,
        )?;
        let offset = value.trailing_zeros() as u16;
        let start = self.key * 64 + offset;
        let value = value >> offset;
        let num_set = value.trailing_ones() as u16;
        let mut end_inclusive = start + (num_set - 1);
        if num_set + offset != 64 {
            self.value &= !0 << (num_set + offset);
            return Some(start..=end_inclusive);
        }
        self.value = 0;
        if self.key == self.key_back {
            return Some(start..=end_inclusive);
        }
        loop {
            debug_assert!(self.key < self.key_back);
            self.key += 1;
            self.value = if self.key == self.key_back {
                mem::replace(&mut self.value_back, 0)
            } else {
                // Safety:
                //   - self.key and self.key_back are always kept in bounds
                unsafe { *self.bits.borrow().get_unchecked(self.key as usize) }
            };
            let set_bits = self.value.trailing_ones() as u16;
            end_inclusive += set_bits;
            if set_bits != 64 || self.key == self.key_back {
                if set_bits != 64 {
                    self.value &= !0 << set_bits;
                } else {
                    self.value = 0;
                }
                return Some(start..=end_inclusive);
            }
        }
    }

    pub(crate) fn next_range_back(&mut self) -> Option<RangeInclusive<u16>> {
        let value_dst = advance_back_to_next_nonzero_word(
            &mut self.key,
            &mut self.value,
            self.bits.borrow(),
            &mut self.key_back,
            &mut self.value_back,
        )?;

        let end_offset = value_dst.leading_zeros() as u16;
        let end_inclusive = self.key_back * 64 + (63 - end_offset);
        let value = *value_dst << end_offset;
        let num_set = value.leading_ones() as u16;
        let mut start = end_inclusive - (num_set - 1);
        if num_set + end_offset != 64 {
            *value_dst &= !0 >> (num_set + end_offset);
            return Some(start..=end_inclusive);
        }
        *value_dst = 0;
        if self.key == self.key_back {
            return Some(start..=end_inclusive);
        }
        loop {
            debug_assert!(self.key_back > self.key);
            self.key_back -= 1;
            let value_dst = if self.key_back == self.key {
                &mut self.value
            } else {
                // Safety:
                //   - self.key and self.key_back are always kept in bounds
                let value = unsafe { *self.bits.borrow().get_unchecked(self.key_back as usize) };
                self.value_back = value;
                &mut self.value_back
            };
            let set_bits = value_dst.leading_ones() as u16;
            start -= set_bits;
            if set_bits != 64 || self.key_back == self.key {
                if set_bits != 64 {
                    *value_dst &= !0 >> set_bits;
                } else {
                    *value_dst = 0;
                }
                return Some(start..=end_inclusive);
            }
        }
    }

    pub(crate) fn peek(&self) -> Option<u16> {
        let mut key = self.key;
        let mut value = self.value;
        let mut key_back = self.key_back;
        let mut value_back = self.value_back;
        let value = advance_to_next_nonzero_word(
            &mut key,
            &mut value,
            self.bits.borrow(),
            &mut key_back,
            &mut value_back,
        )?;

        let index = value.trailing_zeros() as u16;
        Some(64 * key + index)
    }

    pub(crate) fn peek_back(&self) -> Option<u16> {
        let mut key = self.key;
        let mut key_back = self.key_back;
        let mut value = self.value;
        let mut value_back = self.value_back;
        let value = advance_back_to_next_nonzero_word(
            &mut key,
            &mut value,
            self.bits.borrow(),
            &mut key_back,
            &mut value_back,
        )?;
        let index_from_left = value.leading_zeros() as u16;
        let index = 63 - index_from_left;
        Some(64 * key_back + index)
    }

    /// Read multiple values from the iterator into `dst`.
    /// Returns a mutable slice of `dst` that contains the read values.
    ///
    /// This can be significantly faster than calling `next()` repeatedly.
    pub fn next_many<'a>(&mut self, high: u16, dst: &'a mut [u32]) -> &'a mut [u32] {
        if dst.is_empty() {
            return &mut [];
        }

        let mut count = 0;
        let bits = self.bits.borrow();

        while count < dst.len() {
            // Advance to next non-zero word if current is empty
            if self.value == 0 {
                if self.key >= self.key_back {
                    break;
                }
                loop {
                    self.key += 1;
                    if self.key == self.key_back {
                        self.value = core::mem::replace(&mut self.value_back, 0);
                        break;
                    }
                    // Safety: key is always in bounds
                    self.value = unsafe { *bits.get_unchecked(self.key as usize) };
                    if self.value != 0 {
                        break;
                    }
                }
                if self.value == 0 {
                    break;
                }
            }

            // Extract set bits from current word
            let base = self.key * 64;
            while self.value != 0 && count < dst.len() {
                let bit_pos = self.value.trailing_zeros() as u16;
                dst[count] = util::join(high, base + bit_pos);
                count += 1;
                // Clear the lowest set bit
                self.value &= self.value - 1;
            }
        }

        &mut dst[..count]
    }
}

fn advance_to_next_nonzero_word<'a>(
    key: &mut u16,
    value: &'a mut u64,
    bits: &[u64; BITMAP_LENGTH],
    key_back: &mut u16,
    value_back: &'a mut u64,
) -> Option<&'a mut u64> {
    if *value == 0 {
        if *key >= *key_back {
            return None;
        }
        loop {
            debug_assert!(*key < *key_back);
            *key += 1;
            if *key == *key_back {
                *value = mem::replace(value_back, 0);
                if *value == 0 {
                    return None;
                }
                break;
            }
            // Safety:
            //   - self.key and self.key_back are always kept in bounds
            *value = unsafe { *bits.get_unchecked(*key as usize) };
            if *value != 0 {
                break;
            }
        }
    }
    debug_assert!(*value != 0);
    Some(value)
}

fn advance_back_to_next_nonzero_word<'a>(
    key: &mut u16,
    value: &'a mut u64,
    bits: &[u64; BITMAP_LENGTH],
    key_back: &mut u16,
    value_back: &'a mut u64,
) -> Option<&'a mut u64> {
    if *key_back > *key {
        if *value_back != 0 {
            return Some(value_back);
        }
        loop {
            debug_assert!(key_back > key);
            *key_back -= 1;
            if *key_back == *key {
                break;
            }
            // Safety:
            //   - self.key and self.key_back are always kept in bounds
            *value_back = unsafe { *bits.get_unchecked(*key_back as usize) };
            if *value_back != 0 {
                return Some(value_back);
            }
        }
    }
    debug_assert!(*key_back == *key);
    if *value != 0 {
        Some(value)
    } else {
        None
    }
}

impl<B: Borrow<[u64; BITMAP_LENGTH]>> Iterator for BitmapIter<B> {
    type Item = u16;

    fn next(&mut self) -> Option<u16> {
        let value = advance_to_next_nonzero_word(
            &mut self.key,
            &mut self.value,
            self.bits.borrow(),
            &mut self.key_back,
            &mut self.value_back,
        )?;
        let index = value.trailing_zeros() as u16;
        *value &= *value - 1;
        Some(64 * self.key + index)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let mut len: u32 = self.value.count_ones();
        if self.key < self.key_back {
            for v in &self.bits.borrow()[self.key as usize + 1..self.key_back as usize] {
                len += v.count_ones();
            }
            len += self.value_back.count_ones();
        }
        (len as usize, Some(len as usize))
    }

    fn count(self) -> usize
    where
        Self: Sized,
    {
        self.len()
    }
}

impl<B: Borrow<[u64; BITMAP_LENGTH]>> DoubleEndedIterator for BitmapIter<B> {
    fn next_back(&mut self) -> Option<Self::Item> {
        let value_dst = advance_back_to_next_nonzero_word(
            &mut self.key,
            &mut self.value,
            self.bits.borrow(),
            &mut self.key_back,
            &mut self.value_back,
        )?;
        let index_from_left = value_dst.leading_zeros() as u16;
        let index = 63 - index_from_left;
        *value_dst &= !(1 << index);
        Some(64 * self.key_back + index)
    }
}

impl<B: Borrow<[u64; BITMAP_LENGTH]>> ExactSizeIterator for BitmapIter<B> {}

#[inline]
pub fn key(index: u16) -> usize {
    index as usize / 64
}

#[inline]
pub fn bit(index: u16) -> usize {
    index as usize % 64
}

#[inline(always)]
fn op_bitmaps<S: Simd>(
    simd: S,
    bits1: &mut BitmapStore,
    bits2: &BitmapStore,
    op_vec: impl Fn(u64x8<S>, u64x8<S>) -> u64x8<S>,
) {
    // The popcount can overflow after 31 iterations (8 * 32 = 256), so
    // every 16 iterations (the next lowest power of two), widen to u16s.
    const ITERATIONS_PER_WIDEN: usize = 16;
    const _: () = assert!(8 * ITERATIONS_PER_WIDEN <= u8::MAX as usize);

    let (lhs_chunks, []) = bits1.bits.as_chunks_mut::<8>() else {
        unreachable!();
    };
    let (rhs_chunks, []) = bits2.bits.as_chunks::<8>() else {
        unreachable!();
    };
    assert_eq!(lhs_chunks.len(), rhs_chunks.len());

    let mut len_acc = u16x32::splat(simd, 0);
    for (lhs_chunks, rhs_chunks) in iter::zip(
        lhs_chunks.chunks_mut(ITERATIONS_PER_WIDEN),
        rhs_chunks.chunks(ITERATIONS_PER_WIDEN),
    ) {
        let mut inner_acc = u8x64::splat(simd, 0);
        for (lhs_chunk, rhs_chunk) in iter::zip(lhs_chunks, rhs_chunks) {
            let lhs_vec = u64x8::load_array_ref(simd, lhs_chunk);
            let rhs_vec = u64x8::load_array_ref(simd, rhs_chunk);
            let result_vec = op_vec(lhs_vec, rhs_vec);
            result_vec.store_array(lhs_chunk);
            inner_acc += result_vec.to_bytes().count_ones();
        }
        len_acc += inner_acc.pairwise_widening_add();
    }

    bits1.len = u64::from(len_acc.pairwise_widening_add().reduce_sum());
}

impl BitOrAssign<&Self> for BitmapStore {
    fn bitor_assign(&mut self, rhs: &Self) {
        dispatch!(level(), simd => op_bitmaps(simd, self, rhs, BitOr::bitor));
        // Result bits come from `self` or `rhs`, so take the larger `h`.
        self.h = self.h.max(rhs.h);
    }
}

impl BitOrAssign<&ArrayStore> for BitmapStore {
    fn bitor_assign(&mut self, rhs: &ArrayStore) {
        for &index in rhs.iter() {
            let (key, bit) = (key(index), bit(index));
            let old_w = self.bits[key];
            let new_w = old_w | (1 << bit);
            self.len += (old_w ^ new_w) >> bit;
            self.h = self.h.max(key);
            self.bits[key] = new_w;
        }
    }
}

impl BitAndAssign<&Self> for BitmapStore {
    fn bitand_assign(&mut self, rhs: &Self) {
        dispatch!(level(), simd => op_bitmaps(simd, self, rhs, BitAnd::bitand));
        // Result bits must be in both `self` and `rhs`, so take the smaller `h`.
        self.h = self.h.min(rhs.h);
    }
}

impl SubAssign<&Self> for BitmapStore {
    #[allow(clippy::suspicious_op_assign_impl)]
    fn sub_assign(&mut self, rhs: &Self) {
        dispatch!(level(), simd => op_bitmaps(simd, self, rhs, |l, r| l & !r));
    }
}

impl SubAssign<&ArrayStore> for BitmapStore {
    #[allow(clippy::suspicious_op_assign_impl)]
    fn sub_assign(&mut self, rhs: &ArrayStore) {
        for &index in rhs.iter() {
            let (key, bit) = (key(index), bit(index));
            let old_w = self.bits[key];
            let new_w = old_w & !(1 << bit);
            self.len -= (old_w ^ new_w) >> bit;
            self.bits[key] = new_w;
        }
    }
}

impl BitXorAssign<&Self> for BitmapStore {
    fn bitxor_assign(&mut self, rhs: &Self) {
        dispatch!(level(), simd => op_bitmaps(simd, self, rhs, BitXor::bitxor));
        // Result bits come from `self` or `rhs`, so take the larger `h`.
        self.h = self.h.max(rhs.h);
    }
}

impl BitXorAssign<&ArrayStore> for BitmapStore {
    fn bitxor_assign(&mut self, rhs: &ArrayStore) {
        let mut len = self.len as i64;
        for &index in rhs.iter() {
            let (key, bit) = (key(index), bit(index));
            let old_w = self.bits[key];
            let new_w = old_w ^ (1 << bit);
            len += 1 - 2 * (((1 << bit) & old_w) >> bit) as i64; // +1 or -1
            self.h = self.h.max(key);
            self.bits[key] = new_w;
        }
        self.len = len as u64;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fearless_simd::Level;

    #[test]
    fn test_bitmap_remove_smallest() {
        let mut store = BitmapStore::new();
        let range = RangeInclusive::new(1, 3);
        store.insert_range(range);
        let range_second = RangeInclusive::new(5, 65535);
        // store.bits[0] = 0b1111111111111111111111111111111111111111111111111111111111101110
        store.insert_range(range_second);
        store.remove_smallest(2);
        assert_eq!(
            store.bits[0],
            0b1111111111111111111111111111111111111111111111111111111111101000
        );
    }

    #[test]
    fn test_bitmap_remove_biggest() {
        let mut store = BitmapStore::new();
        let range = RangeInclusive::new(1, 3);
        store.insert_range(range);
        let range_second = RangeInclusive::new(5, 65535);
        // store.bits[1023] = 0b1111111111111111111111111111111111111111111111111111111111111111
        store.insert_range(range_second);
        store.remove_biggest(2);
        assert_eq!(
            store.bits[1023],
            0b11111111111111111111111111111111111111111111111111111111111111
        );
        assert_eq!(store.h, 1023);
    }

    #[test]
    fn test_bitmap_remove_biggest_lowers_h() {
        let mut store = BitmapStore::new();
        store.insert_range(0..=15 * 64);
        store.insert(78 * 64);

        assert_eq!(store.h, 78);
        store.remove_biggest(1);
        assert!(store.h < 78);
        assert_eq!(store.max(), Some(15 * 64));

        store.remove_biggest(1);
        assert_eq!(store.h, 14);
        assert_eq!(store.max(), Some(15 * 64 - 1));

        store.remove_biggest(10);
        assert_eq!(store.max(), Some(14 * 64 + 53));
        assert_eq!(store.len(), 950);
    }

    #[test]
    fn test_bitmap_clear_resets_h() {
        let mut store = BitmapStore::new();
        store.insert(65535);
        assert_eq!(store.h, 1023);
        store.clear();
        assert_eq!(store.h, 0);
        assert_eq!(store.max(), None);
    }

    #[test]
    fn test_bitmap_iter_bounded_by_h() {
        let mut store = BitmapStore::new();
        store.insert_range(3..=10);
        assert_eq!(store.h, 0);
        assert_eq!(store.iter().len(), 8);
        assert!(store.iter().eq(3..=10));
        assert!(store.iter().rev().eq((3..=10).rev()));
        assert_eq!(store.iter().next_range_back(), Some(3..=10));

        // `remove` doesn't lower `h`, so it is left above the highest non-zero word.
        store.insert_range(60..=200);
        store.insert(78 * 64);
        store.remove(78 * 64);
        assert_eq!(store.h, 78);
        let expected = (3..=10).chain(60..=200);
        assert_eq!(store.iter().len(), expected.clone().count());
        assert!(store.iter().eq(expected.clone()));
        assert!(store.iter().rev().eq(expected.clone().rev()));
        assert_eq!(store.iter().next_range_back(), Some(60..=200));
        assert!(store.clone().into_iter().rev().eq(expected.rev()));

        store.insert_range(65_500..=u16::MAX);
        assert_eq!(store.h, 1023);
        let expected = (3..=10).chain(60..=200).chain(65_500..=u16::MAX);
        assert_eq!(store.iter().len(), expected.clone().count());
        assert!(store.iter().eq(expected.clone()));
        assert!(store.iter().rev().eq(expected.clone().rev()));
        assert_eq!(store.iter().next_back(), Some(u16::MAX));
        assert_eq!(store.iter().next_range_back(), Some(65_500..=u16::MAX));
        assert!(store.into_iter().rev().eq(expected.rev()));
    }

    #[test]
    fn test_bitmap_is_disjoint_bounded_by_h() {
        let mut low = BitmapStore::new();
        low.insert_range(0..=100);
        let mut high = BitmapStore::new();
        high.insert_range(101..=65535);
        assert!(low.is_disjoint(&high));
        assert!(high.is_disjoint(&low));

        high.insert(100);
        assert!(!low.is_disjoint(&high));
        assert!(!high.is_disjoint(&low));
    }

    #[test]
    fn test_bitmap_intersection_len_bounded_by_h() {
        let mut low = BitmapStore::new();
        low.insert_range(0..=100);
        let mut high = BitmapStore::new();
        high.insert_range(90..=65535);
        assert_eq!(low.intersection_len_bitmap(&high), 11);
        assert_eq!(high.intersection_len_bitmap(&low), 11);
    }

    #[test]
    fn test_bitmap_is_subset_bounded_by_h() {
        let mut low = BitmapStore::new();
        low.insert_range(0..=100);
        let mut all = BitmapStore::new();
        all.insert_range(0..=65535);
        assert!(low.is_subset(&all));
        assert!(!all.is_subset(&low));

        let mut high = BitmapStore::new();
        high.insert_range(0..=100);
        high.insert(65535);
        assert!(low.is_subset(&high));
        assert!(!high.is_subset(&low));
    }

    #[test]
    fn test_bitmap_bitand_lowers_h() {
        let mut low = BitmapStore::new();
        low.insert_range(0..=100);
        let mut all = BitmapStore::new();
        all.insert_range(0..=65535);

        all &= &low;
        assert_eq!(all.h, 1);
        assert_eq!(all.max(), Some(100));
        assert_eq!(all.len(), 101);
    }

    #[test]
    fn test_bitmap_remove_range_lowers_h() {
        let mut store = BitmapStore::new();
        store.insert_range(0..=15 * 64 + 40);
        store.insert(78 * 64);

        assert_eq!(store.remove_range(79 * 64..=65535), 0);
        assert_eq!(store.h, 78);

        assert_eq!(store.remove_range(62 * 64 + 32..=65535), 1);
        assert_eq!(store.h, 61);
        assert_eq!(store.max(), Some(15 * 64 + 40));

        assert_eq!(store.remove_range(15 * 64..=62 * 64 + 32), 41);
        assert_eq!(store.h, 14);
        assert_eq!(store.max(), Some(15 * 64 - 1));

        assert_eq!(store.remove_range(14 * 64 + 4..=14 * 64 + 9), 6);
        assert_eq!(store.h, 14);

        assert_eq!(store.remove_range(14 * 64 + 54..=14 * 64 + 63), 10);
        assert_eq!(store.h, 14);
        assert_eq!(store.max(), Some(14 * 64 + 53));
        assert_eq!(store.len(), 944);
    }

    #[test]
    fn test_bitmap_retain_lowers_h() {
        let mut store = BitmapStore::new();
        store.insert_range(0..=65535);

        store.retain(|v| v % 2 == 0 && v <= 15 * 64 + 38);
        assert_eq!(store.h, 15);
        assert_eq!(store.max(), Some(15 * 64 + 38));
        assert_eq!(store.len(), 500);

        store.retain(|_| false);
        assert_eq!(store.h, 0);
        assert_eq!(store.max(), None);
    }

    #[test]
    fn test_simd_popcounts() {
        fn validate_popcounts_equal(level: Level, data: &[u64; BITMAP_LENGTH], name: &str) {
            let expected: u64 = data.iter().map(|word| u64::from(word.count_ones())).sum();
            let native = dispatch!(level, simd => native_popcount(simd, data));
            let harley_seal = dispatch!(level, simd => harley_seal_popcount(simd, data));
            assert_eq!(expected, native, "native popcount failed for {}", name);
            assert_eq!(expected, harley_seal, "harley-seal popcount failed for {}", name);
        }

        let level = Level::try_detect().unwrap_or_else(Level::baseline);

        validate_popcounts_equal(level, &[0; _], "empty");
        validate_popcounts_equal(level, &[!0; _], "full");
        validate_popcounts_equal(level, &[0x1; _], "bit per word");
        validate_popcounts_equal(level, &[0x5555_5555_5555_5555; _], "odd bits");
        validate_popcounts_equal(level, &[0xAAAA_AAAA_AAAA_AAAA; _], "even bits");

        let mut only_one = [0; BITMAP_LENGTH];
        *only_one.last_mut().unwrap() = 1;
        validate_popcounts_equal(level, &only_one, "only one");
    }

    fn count_runs_scalar(bits: &[u64; BITMAP_LENGTH]) -> u64 {
        let mut runs = 0;
        let mut prev_set = false;
        for bit in 0..BITMAP_LENGTH * 64 {
            let set = bits[bit / 64] & (1 << (bit % 64)) != 0;
            if set && !prev_set {
                runs += 1;
            }
            prev_set = set;
        }
        runs
    }

    /// Checks that `count_runs_up_to` is exact up to the limit, and above it returns a lower bound
    /// that still exceeds the limit.
    fn assert_count_runs_up_to(bits: &[u64; BITMAP_LENGTH], name: &str) {
        let expected = count_runs_scalar(bits);
        let scalar = count_run_starts_scalar(&bits[..1], &[0])
            + count_run_starts_scalar(&bits[1..], &bits[..BITMAP_LENGTH - 1]);
        assert_eq!(scalar, expected, "{name}");
        let half = expected / 2;
        let detected = Level::try_detect().unwrap_or_else(Level::baseline);
        for level in [detected, Level::baseline()] {
            for limit in [0, 1, 100, 2047, half, expected, u64::MAX] {
                let got = dispatch!(level, simd => count_runs_up_to_impl(simd, bits, limit));
                if expected <= limit {
                    assert_eq!(got, expected, "{name}, limit {limit}");
                } else {
                    assert!(
                        limit < got && got <= expected,
                        "{name}, limit {limit}, got {got}, expected {expected}"
                    );
                }
            }
        }
    }

    #[test]
    fn test_count_runs_edge_cases() {
        assert_count_runs_up_to(&[0; _], "empty");
        assert_count_runs_up_to(&[!0; _], "full");
        assert_count_runs_up_to(&[0x5555_5555_5555_5555; _], "odd bits");
        assert_count_runs_up_to(&[0xAAAA_AAAA_AAAA_AAAA; _], "even bits");
        assert_count_runs_up_to(&[1 << 63; _], "top bit");
        assert_count_runs_up_to(&[1; _], "bottom bit");
        assert_count_runs_up_to(&[(1 << 63) | 1; _], "runs across words");

        // Runs from the first word into the vectors, across vectors, across the 64-word batches
        // between limit checks, and from the vectors into the scalar tail. The vectors start at
        // word 1, after which whole vectors of 8 words run up to the tail.
        let tail = 1 + (BITMAP_LENGTH - 1) / 8 * 8;
        for word in [
            0,
            1,
            7,
            8,
            9,
            16,
            64,
            65,
            tail - 2,
            tail - 1,
            tail,
            BITMAP_LENGTH - 2,
            BITMAP_LENGTH - 1,
        ] {
            let mut bits = [0; BITMAP_LENGTH];
            bits[word] = 1 << 63;
            if word + 1 < BITMAP_LENGTH {
                bits[word + 1] = 1;
            }
            assert_count_runs_up_to(&bits, &format!("run across word {word}"));
            bits[word] = !0;
            assert_count_runs_up_to(&bits, &format!("full word {word}"));
        }
    }

    proptest::proptest! {
        // Words are empty, full, or random at a few densities, so the run counts vary widely.
        #[test]
        fn proptest_count_runs(
            words in proptest::collection::vec((0u8..5, proptest::prelude::any::<[u64; 2]>()), BITMAP_LENGTH)
        ) {
            let mut bits = [0; BITMAP_LENGTH];
            for (word, (kind, [a, b])) in core::iter::zip(&mut bits, words) {
                *word = match kind {
                    0 => 0,
                    1 => !0,
                    2 => a,
                    3 => a & b,
                    _ => a | b,
                };
            }
            assert_count_runs_up_to(&bits, "random");
        }
    }
}
