use bytemuck::cast_slice_mut;
use byteorder::{LittleEndian, ReadBytesExt};
use core::cmp::Ordering;
use core::convert::Infallible;
use std::error::Error;
use std::io::{self, SeekFrom};
use std::mem;
use std::ops::RangeInclusive;

use crate::bitmap::container::Container;
use crate::bitmap::serialization::{
    NO_OFFSET_THRESHOLD, OFFSET_BYTES, SERIAL_COOKIE, SERIAL_COOKIE_NO_RUNCONTAINER,
};
use crate::RoaringBitmap;

use super::container::ARRAY_LIMIT;
use super::store::{ArrayStore, BitmapStore, Interval, IntervalStore, Store, BITMAP_LENGTH};

const STACK_CONTAINERS: usize = 32;

enum SmallBuf<T: Copy, const N: usize> {
    Stack([T; N], usize),
    Heap(Vec<T>),
}

impl<T: Copy, const N: usize> SmallBuf<T, N> {
    fn new_zeroed(len: usize, zero: T) -> Self {
        if len <= N {
            Self::Stack([zero; N], len)
        } else {
            Self::Heap(vec![zero; len])
        }
    }

    fn as_slice(&self) -> &[T] {
        match self {
            Self::Stack(arr, len) => &arr[..*len],
            Self::Heap(vec) => vec.as_slice(),
        }
    }

    fn as_mut_slice(&mut self) -> &mut [T] {
        match self {
            Self::Stack(arr, len) => &mut arr[..*len],
            Self::Heap(vec) => vec.as_mut_slice(),
        }
    }
}

struct SerializedHeader {
    descriptions: SmallBuf<[u16; 2], STACK_CONTAINERS>,
    run_container_bitmap: Option<SmallBuf<u8, { STACK_CONTAINERS / 8 }>>,
}

impl SerializedHeader {
    fn parse_and_skip_offsets<R: io::Read>(reader: &mut R) -> io::Result<Self> {
        let (size, has_offsets, has_run_containers) = {
            let cookie = reader.read_u32::<LittleEndian>()?;
            if cookie == SERIAL_COOKIE_NO_RUNCONTAINER {
                (reader.read_u32::<LittleEndian>()? as usize, true, false)
            } else if (cookie as u16) == SERIAL_COOKIE {
                let size = ((cookie >> 16) + 1) as usize;
                (size, size >= NO_OFFSET_THRESHOLD, true)
            } else {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "unknown cookie value"));
            }
        };

        if size > u16::MAX as usize + 1 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "size is greater than supported",
            ));
        }

        let run_container_bitmap = if has_run_containers {
            let mut bitmap = SmallBuf::new_zeroed(size.div_ceil(8), 0u8);
            reader.read_exact(bitmap.as_mut_slice())?;
            Some(bitmap)
        } else {
            None
        };

        let mut descriptions = SmallBuf::new_zeroed(size, [0u16; 2]);
        reader.read_exact(cast_slice_mut(descriptions.as_mut_slice()))?;

        let mut last_key = None::<u16>;
        for [key, len] in descriptions.as_mut_slice() {
            *key = u16::from_le(*key);
            *len = u16::from_le(*len);
            if let Some(prev) = last_key.replace(*key) {
                if *key <= prev {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "container keys are not sorted",
                    ));
                }
            }
        }

        if has_offsets {
            skip_bytes(reader, size * OFFSET_BYTES)?;
        }

        Ok(Self { descriptions, run_container_bitmap })
    }

    #[inline]
    fn descriptions(&self) -> &[[u16; 2]] {
        self.descriptions.as_slice()
    }

    #[inline]
    fn is_run_container(&self, index: usize) -> bool {
        self.run_container_bitmap
            .as_ref()
            .is_some_and(|bm| bm.as_slice()[index / 8] & (1 << (index % 8)) != 0)
    }
}

fn skip_bytes<R: io::Read>(reader: &mut R, mut remaining: usize) -> io::Result<()> {
    let mut discard = [0u8; 64];
    while remaining > 0 {
        let to_read = remaining.min(discard.len());
        reader.read_exact(&mut discard[..to_read])?;
        remaining -= to_read;
    }
    Ok(())
}

fn read_array_each<R: io::Read>(
    reader: &mut R,
    mut remaining: usize,
    mut f: impl FnMut(u16),
) -> io::Result<()> {
    let mut buf = [0u16; 256];
    while remaining > 0 {
        let count = remaining.min(buf.len());
        reader.read_exact(cast_slice_mut(&mut buf[..count]))?;
        for &val_le in &buf[..count] {
            f(u16::from_le(val_le));
        }
        remaining -= count;
    }
    Ok(())
}

fn read_run_count<R: io::Read>(reader: &mut R) -> io::Result<usize> {
    let n_runs = reader.read_u16::<LittleEndian>()? as usize;
    if n_runs == 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "run container with zero runs"));
    }
    Ok(n_runs)
}

fn read_runs_each<R: io::Read>(
    reader: &mut R,
    mut remaining: usize,
    mut f: impl FnMut(u16, u16),
) -> io::Result<()> {
    let mut buf = [[0u16; 2]; 128];
    let mut last_end = None::<u16>;
    while remaining > 0 {
        let count = remaining.min(buf.len());
        reader.read_exact(cast_slice_mut(&mut buf[..count]))?;
        for &[start_le, len_le] in &buf[..count] {
            let start = u16::from_le(start_le);
            let len = u16::from_le(len_le);
            let end = start.checked_add(len).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "run container interval overflow")
            })?;
            if let Some(prev_end) = last_end.replace(end) {
                if start <= prev_end.saturating_add(1) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "run container intervals overlap or are unsorted",
                    ));
                }
            }
            f(start, end);
        }
        remaining -= count;
    }
    Ok(())
}

fn read_run_store<R: io::Read>(reader: &mut R) -> io::Result<IntervalStore> {
    let n_runs = read_run_count(reader)?;
    let mut intervals = Vec::with_capacity(n_runs);
    read_runs_each(reader, n_runs, |s, e| intervals.push(Interval::new_unchecked(s, e)))?;
    Ok(IntervalStore::from_vec_unchecked(intervals))
}

fn read_bitmap_store<R: io::Read>(reader: &mut R, cardinality: u64) -> io::Result<BitmapStore> {
    let mut values = Box::new([0u64; BITMAP_LENGTH]);
    reader.read_exact(cast_slice_mut(&mut values[..]))?;
    #[cfg(not(target_endian = "little"))]
    for word in values.iter_mut() {
        *word = u64::from_le(*word);
    }
    Ok(BitmapStore::from_unchecked(cardinality, values))
}

fn decode_container_from_reader<R: io::Read>(
    key: u16,
    cardinality: u64,
    is_run: bool,
    reader: &mut R,
) -> io::Result<Container> {
    let store = if is_run {
        Store::Run(read_run_store(reader)?)
    } else if cardinality <= ARRAY_LIMIT {
        let mut values = vec![0u16; cardinality as usize];
        reader.read_exact(cast_slice_mut(&mut values))?;
        #[cfg(not(target_endian = "little"))]
        for value in &mut values {
            *value = u16::from_le(*value);
        }
        Store::Array(ArrayStore::from_vec_unchecked(values))
    } else {
        Store::Bitmap(read_bitmap_store(reader, cardinality)?)
    };
    Ok(Container { key, store })
}

fn merge_array_with_array_reader<R: io::Read>(
    arr: &ArrayStore,
    cardinality: usize,
    reader: &mut R,
) -> io::Result<Store> {
    let mut rhs = SmallBuf::<u16, 512>::new_zeroed(cardinality, 0);
    reader.read_exact(cast_slice_mut(rhs.as_mut_slice()))?;
    #[cfg(not(target_endian = "little"))]
    for val in rhs.as_mut_slice() {
        *val = u16::from_le(*val);
    }
    let merged = arr.bitor_slice(rhs.as_slice());
    if merged.len() > ARRAY_LIMIT {
        Ok(Store::Bitmap(merged.to_bitmap_store()))
    } else {
        Ok(Store::Array(merged))
    }
}

fn union_container_assign_with_reader<R: io::Read>(
    container: &mut Container,
    cardinality: u64,
    is_run: bool,
    reader: &mut R,
) -> io::Result<()> {
    match &mut container.store {
        Store::Bitmap(bits) => {
            if is_run {
                let n_runs = read_run_count(reader)?;
                read_runs_each(reader, n_runs, |s, e| {
                    bits.insert_range(s..=e);
                })?;
            } else if cardinality <= ARRAY_LIMIT {
                read_array_each(reader, cardinality as usize, |v| {
                    bits.insert(v);
                })?;
            } else {
                bits.bitor_assign_le_reader(reader)?;
            }
        }
        Store::Array(arr) => {
            if is_run {
                let mut runs = read_run_store(reader)?;
                runs |= &*arr;
                container.store = Store::Run(runs);
            } else if cardinality <= ARRAY_LIMIT {
                const TINY_INSERT: usize = 8;
                let card = cardinality as usize;
                if card <= TINY_INSERT && arr.len() + cardinality <= ARRAY_LIMIT {
                    let mut rhs = [0u16; TINY_INSERT];
                    reader.read_exact(cast_slice_mut(&mut rhs[..card]))?;
                    for &val_le in &rhs[..card] {
                        arr.insert(u16::from_le(val_le));
                    }
                } else {
                    container.store = merge_array_with_array_reader(arr, card, reader)?;
                }
            } else {
                let mut bits = read_bitmap_store(reader, cardinality)?;
                bits |= &*arr;
                container.store = Store::Bitmap(bits);
            }
        }
        Store::Run(runs) => {
            if is_run {
                let n_runs = read_run_count(reader)?;
                read_runs_each(reader, n_runs, |s, e| {
                    runs.insert_range(s..=e);
                })?;
            } else if cardinality <= ARRAY_LIMIT {
                read_array_each(reader, cardinality as usize, |v| {
                    runs.insert(v);
                })?;
            } else {
                let mut bits = read_bitmap_store(reader, cardinality)?;
                for iv in runs.iter_intervals() {
                    bits.insert_range(iv.start()..=iv.end());
                }
                container.store = Store::Bitmap(bits);
            }
        }
    }
    Ok(())
}

fn union_container_borrowed_with_reader<R: io::Read>(
    container: &Container,
    cardinality: u64,
    is_run: bool,
    reader: &mut R,
) -> io::Result<Container> {
    let key = container.key;
    let store = match &container.store {
        Store::Array(arr) => {
            if is_run {
                let mut runs = read_run_store(reader)?;
                runs |= arr;
                Store::Run(runs)
            } else if cardinality <= ARRAY_LIMIT {
                merge_array_with_array_reader(arr, cardinality as usize, reader)?
            } else {
                let mut bits = read_bitmap_store(reader, cardinality)?;
                bits |= arr;
                Store::Bitmap(bits)
            }
        }
        Store::Run(runs) if !is_run && cardinality > ARRAY_LIMIT => {
            let mut bits = read_bitmap_store(reader, cardinality)?;
            for iv in runs.iter_intervals() {
                bits.insert_range(iv.start()..=iv.end());
            }
            Store::Bitmap(bits)
        }
        Store::Bitmap(_) | Store::Run(_) => {
            let mut out = container.clone();
            union_container_assign_with_reader(&mut out, cardinality, is_run, reader)?;
            return Ok(out);
        }
    };
    Ok(Container { key, store })
}

fn count_new_keys(existing: &[Container], descriptions: &[[u16; 2]]) -> usize {
    if existing.len() > descriptions.len() * 8 {
        let mut new_keys = 0usize;
        let mut pos = 0usize;
        for &[key, _] in descriptions {
            match existing[pos..].binary_search_by_key(&key, |c| c.key) {
                Ok(rel) => pos += rel + 1,
                Err(rel) => {
                    new_keys += 1;
                    pos += rel;
                }
            }
        }
        return new_keys;
    }

    let mut new_keys = 0usize;
    let mut i = 0usize;
    let mut j = 0usize;
    while i < existing.len() && j < descriptions.len() {
        match existing[i].key.cmp(&descriptions[j][0]) {
            Ordering::Less => i += 1,
            Ordering::Equal => {
                i += 1;
                j += 1;
            }
            Ordering::Greater => {
                new_keys += 1;
                j += 1;
            }
        }
    }
    new_keys + (descriptions.len() - j)
}

impl RoaringBitmap {
    /// Computes the intersection between a materialized [`RoaringBitmap`] and a serialized one.
    ///
    /// This is faster and more space efficient when you only need the intersection result.
    /// It reduces the number of deserialized internal container and therefore
    /// the number of allocations and copies of bytes.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use roaring::RoaringBitmap;
    /// use std::io::Cursor;
    ///
    /// let rb1: RoaringBitmap = (1..4).collect();
    /// let rb2: RoaringBitmap = (3..5).collect();
    ///
    /// // Let's say the rb2 bitmap is serialized
    /// let mut bytes = Vec::new();
    /// rb2.serialize_into(&mut bytes).unwrap();
    /// let rb2_bytes = Cursor::new(bytes);
    ///
    /// assert_eq!(
    ///     rb1.intersection_with_serialized_unchecked(rb2_bytes).unwrap(),
    ///     rb1 & rb2,
    /// );
    /// ```
    pub fn intersection_with_serialized_unchecked<R>(&self, other: R) -> io::Result<RoaringBitmap>
    where
        R: io::Read + io::Seek,
    {
        RoaringBitmap::intersection_with_serialized_impl::<R, _, Infallible, _, Infallible>(
            self,
            other,
            |values| Ok(ArrayStore::from_vec_unchecked(values)),
            |len, values| Ok(BitmapStore::from_unchecked(len, values)),
        )
    }

    fn intersection_with_serialized_impl<R, A, AErr, B, BErr>(
        &self,
        mut reader: R,
        a: A,
        b: B,
    ) -> io::Result<RoaringBitmap>
    where
        R: io::Read + io::Seek,
        A: Fn(Vec<u16>) -> Result<ArrayStore, AErr>,
        AErr: Error + Send + Sync + 'static,
        B: Fn(u64, Box<[u64; 1024]>) -> Result<BitmapStore, BErr>,
        BErr: Error + Send + Sync + 'static,
    {
        // First read the cookie to determine which version of the format we are reading
        let (size, has_offsets, has_run_containers) = {
            let cookie = reader.read_u32::<LittleEndian>()?;
            if cookie == SERIAL_COOKIE_NO_RUNCONTAINER {
                (reader.read_u32::<LittleEndian>()? as usize, true, false)
            } else if (cookie as u16) == SERIAL_COOKIE {
                let size = ((cookie >> 16) + 1) as usize;
                (size, size >= NO_OFFSET_THRESHOLD, true)
            } else {
                return Err(io::Error::other("unknown cookie value"));
            }
        };

        // Read the run container bitmap if necessary
        let run_container_bitmap = if has_run_containers {
            let mut bitmap = vec![0u8; size.div_ceil(8)];
            reader.read_exact(&mut bitmap)?;
            Some(bitmap)
        } else {
            None
        };

        if size > u16::MAX as usize + 1 {
            return Err(io::Error::other("size is greater than supported"));
        }

        // Read the container descriptions
        let mut descriptions = vec![[0; 2]; size];
        reader.read_exact(cast_slice_mut(&mut descriptions))?;
        descriptions.iter_mut().for_each(|[ref mut key, ref mut len]| {
            *key = u16::from_le(*key);
            *len = u16::from_le(*len);
        });

        if has_offsets {
            let mut offsets = vec![0; size];
            reader.read_exact(cast_slice_mut(&mut offsets))?;
            offsets.iter_mut().for_each(|offset| *offset = u32::from_le(*offset));
            return self.intersection_with_serialized_impl_with_offsets(
                reader,
                a,
                b,
                &descriptions,
                &offsets,
                run_container_bitmap.as_deref(),
            );
        }

        // Read each container and skip the useless ones
        let mut containers = Vec::new();
        for (i, &[key, len_minus_one]) in descriptions.iter().enumerate() {
            let container = match self.containers.binary_search_by_key(&key, |c| c.key) {
                Ok(index) => self.containers.get(index),
                Err(_) => None,
            };
            let cardinality = u64::from(len_minus_one) + 1;

            // If the run container bitmap is present, check if this container is a run container
            let is_run_container =
                run_container_bitmap.as_ref().is_some_and(|bm| bm[i / 8] & (1 << (i % 8)) != 0);

            let store = if is_run_container {
                let runs = reader.read_u16::<LittleEndian>()?;
                match container {
                    Some(_) => {
                        let mut intervals = vec![[0, 0]; runs as usize];
                        reader.read_exact(cast_slice_mut(&mut intervals))?;
                        intervals.iter_mut().for_each(|[s, len]| {
                            *s = u16::from_le(*s);
                            *len = u16::from_le(*len);
                        });

                        let cardinality = intervals.iter().map(|[_, len]| *len as usize).sum();
                        let mut store = Store::with_capacity(cardinality);
                        intervals.into_iter().try_for_each(
                            |[s, len]| -> Result<(), io::ErrorKind> {
                                let end = s.checked_add(len).ok_or(io::ErrorKind::InvalidData)?;
                                store.insert_range(RangeInclusive::new(s, end));
                                Ok(())
                            },
                        )?;
                        store
                    }
                    None => {
                        let runs_size = mem::size_of::<u16>() * 2 * runs as usize;
                        reader.seek(SeekFrom::Current(runs_size as i64))?;
                        continue;
                    }
                }
            } else if cardinality <= ARRAY_LIMIT {
                match container {
                    Some(_) => {
                        let mut values = vec![0; cardinality as usize];
                        reader.read_exact(cast_slice_mut(&mut values))?;
                        values.iter_mut().for_each(|n| *n = u16::from_le(*n));
                        let array =
                            a(values).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                        Store::Array(array)
                    }
                    None => {
                        let array_size = mem::size_of::<u16>() * cardinality as usize;
                        reader.seek(SeekFrom::Current(array_size as i64))?;
                        continue;
                    }
                }
            } else {
                match container {
                    Some(_) => {
                        let mut values = Box::new([0; BITMAP_LENGTH]);
                        reader.read_exact(cast_slice_mut(&mut values[..]))?;
                        values.iter_mut().for_each(|n| *n = u64::from_le(*n));
                        let bitmap = b(cardinality, values)
                            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                        Store::Bitmap(bitmap)
                    }
                    None => {
                        let bitmap_size = mem::size_of::<u64>() * BITMAP_LENGTH;
                        reader.seek(SeekFrom::Current(bitmap_size as i64))?;
                        continue;
                    }
                }
            };

            if let Some(container) = container {
                let mut other_container = Container { key, store };
                other_container &= container;
                if !other_container.is_empty() {
                    containers.push(other_container);
                }
            }
        }

        Ok(RoaringBitmap { containers })
    }

    fn intersection_with_serialized_impl_with_offsets<R, A, AErr, B, BErr>(
        &self,
        mut reader: R,
        a: A,
        b: B,
        descriptions: &[[u16; 2]],
        offsets: &[u32],
        run_container_bitmap: Option<&[u8]>,
    ) -> io::Result<RoaringBitmap>
    where
        R: io::Read + io::Seek,
        A: Fn(Vec<u16>) -> Result<ArrayStore, AErr>,
        AErr: Error + Send + Sync + 'static,
        B: Fn(u64, Box<[u64; 1024]>) -> Result<BitmapStore, BErr>,
        BErr: Error + Send + Sync + 'static,
    {
        let mut containers = Vec::new();
        for container in &self.containers {
            let i = match descriptions.binary_search_by_key(&container.key, |[k, _]| *k) {
                Ok(index) => index,
                Err(_) => continue,
            };

            // Seek to the bytes of the container we want.
            reader.seek(SeekFrom::Start(offsets[i] as u64))?;

            let [key, len_minus_one] = descriptions[i];
            let cardinality = u64::from(len_minus_one) + 1;

            // If the run container bitmap is present, check if this container is a run container
            let is_run_container =
                run_container_bitmap.as_ref().is_some_and(|bm| bm[i / 8] & (1 << (i % 8)) != 0);

            let store = if is_run_container {
                let runs = reader.read_u16::<LittleEndian>().unwrap();
                let mut intervals = vec![[0, 0]; runs as usize];
                reader.read_exact(cast_slice_mut(&mut intervals)).unwrap();
                intervals.iter_mut().for_each(|[s, len]| {
                    *s = u16::from_le(*s);
                    *len = u16::from_le(*len);
                });

                let cardinality = intervals.iter().map(|[_, len]| *len as usize).sum();
                let mut store = Store::with_capacity(cardinality);
                intervals.into_iter().try_for_each(|[s, len]| -> Result<(), io::ErrorKind> {
                    let end = s.checked_add(len).ok_or(io::ErrorKind::InvalidData)?;
                    store.insert_range(RangeInclusive::new(s, end));
                    Ok(())
                })?;
                store
            } else if cardinality <= ARRAY_LIMIT {
                let mut values = vec![0; cardinality as usize];
                reader.read_exact(cast_slice_mut(&mut values)).unwrap();
                values.iter_mut().for_each(|n| *n = u16::from_le(*n));
                let array = a(values).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                Store::Array(array)
            } else {
                let mut values = Box::new([0; BITMAP_LENGTH]);
                reader.read_exact(cast_slice_mut(&mut values[..])).unwrap();
                values.iter_mut().for_each(|n| *n = u64::from_le(*n));
                let bitmap = b(cardinality, values)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                Store::Bitmap(bitmap)
            };

            let mut other_container = Container { key, store };
            other_container &= container;
            if !other_container.is_empty() {
                containers.push(other_container);
            }
        }

        Ok(RoaringBitmap { containers })
    }

    /// Computes the union between a materialized [`RoaringBitmap`] and a serialized one.
    ///
    /// Instead of deserializing into a temporary [`RoaringBitmap`] before unioning, this streams
    /// container payloads sequentially from `other` using small stack buffers (falling back to the
    /// heap for large headers or array payloads). It only requires [`io::Read`], so it works
    /// directly on byte slices, files, and network streams without seeking.
    ///
    /// This method is memory safe and validates container framing, container count, strictly
    /// increasing container keys, non-zero run counts, and run interval bounds/ordering. Like
    /// [`RoaringBitmap::deserialize_unchecked_from`], it does **not** validate array element
    /// ordering or uniqueness, offset table entries, or bitmap/run container cardinalities against
    /// the serialized header. Violating these unchecked invariants may panic when
    /// `debug_assertions` are enabled or produce an invalid bitmap in release builds.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use roaring::RoaringBitmap;
    ///
    /// let rb1: RoaringBitmap = (1..4).collect();
    /// let rb2: RoaringBitmap = (3..6).collect();
    ///
    /// let mut bytes = Vec::new();
    /// rb2.serialize_into(&mut bytes).unwrap();
    ///
    /// assert_eq!(
    ///     rb1.union_with_serialized_unchecked(&bytes[..]).unwrap(),
    ///     rb1 | rb2,
    /// );
    /// ```
    pub fn union_with_serialized_unchecked<R>(&self, mut other: R) -> io::Result<RoaringBitmap>
    where
        R: io::Read,
    {
        let header = SerializedHeader::parse_and_skip_offsets(&mut other)?;
        let descriptions = header.descriptions();
        if descriptions.is_empty() {
            return Ok(self.clone());
        }

        let new_keys = count_new_keys(&self.containers, descriptions);
        let mut containers = Vec::with_capacity(self.containers.len() + new_keys);
        let mut self_idx = 0usize;

        for (i, &[key, len_minus_one]) in descriptions.iter().enumerate() {
            let cardinality = u64::from(len_minus_one) + 1;
            let is_run = header.is_run_container(i);

            while self_idx < self.containers.len() && self.containers[self_idx].key < key {
                containers.push(self.containers[self_idx].clone());
                self_idx += 1;
            }

            if self_idx < self.containers.len() && self.containers[self_idx].key == key {
                let merged = union_container_borrowed_with_reader(
                    &self.containers[self_idx],
                    cardinality,
                    is_run,
                    &mut other,
                )?;
                containers.push(merged);
                self_idx += 1;
            } else {
                let decoded = decode_container_from_reader(key, cardinality, is_run, &mut other)?;
                containers.push(decoded);
            }
        }

        containers.extend(self.containers[self_idx..].iter().cloned());
        Ok(RoaringBitmap { containers })
    }

    /// Computes the union between a materialized [`RoaringBitmap`] and a serialized one in place.
    ///
    /// This streams container payloads sequentially from `other` directly into existing containers
    /// using small stack buffers (falling back to the heap for large headers or array payloads),
    /// avoiding a temporary [`RoaringBitmap`]. It only requires [`io::Read`], so it works directly
    /// on byte slices, files, and network streams without seeking.
    ///
    /// This method is memory safe and validates container framing, container count, strictly
    /// increasing container keys, non-zero run counts, and run interval bounds/ordering. Like
    /// [`RoaringBitmap::deserialize_unchecked_from`], it does **not** validate array element
    /// ordering or uniqueness, offset table entries, or bitmap/run container cardinalities against
    /// the serialized header. Violating these unchecked invariants may panic when
    /// `debug_assertions` are enabled or produce an invalid bitmap in release builds.
    ///
    /// If an I/O or format error occurs while reading `other`, `self` remains a valid
    /// [`RoaringBitmap`] containing all of its original elements plus any elements merged before
    /// the error.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use roaring::RoaringBitmap;
    ///
    /// let mut rb1: RoaringBitmap = (1..4).collect();
    /// let rb2: RoaringBitmap = (3..6).collect();
    /// let expected = &rb1 | &rb2;
    ///
    /// let mut bytes = Vec::new();
    /// rb2.serialize_into(&mut bytes).unwrap();
    ///
    /// rb1.union_assign_with_serialized_unchecked(&bytes[..]).unwrap();
    /// assert_eq!(rb1, expected);
    /// ```
    pub fn union_assign_with_serialized_unchecked<R>(&mut self, mut other: R) -> io::Result<()>
    where
        R: io::Read,
    {
        let header = SerializedHeader::parse_and_skip_offsets(&mut other)?;
        let descriptions = header.descriptions();
        if descriptions.is_empty() {
            return Ok(());
        }

        let tail_start = match self.containers.last() {
            None => 0,
            Some(last) => descriptions.partition_point(|&[k, _]| k <= last.key),
        };
        let prefix_new_keys = count_new_keys(&self.containers, &descriptions[..tail_start]);
        if prefix_new_keys == 0 {
            let mut cursor = 0usize;
            for (i, &[key, len_minus_one]) in descriptions[..tail_start].iter().enumerate() {
                let cardinality = u64::from(len_minus_one) + 1;
                let is_run = header.is_run_container(i);

                let idx = if self.containers[cursor].key == key {
                    cursor
                } else {
                    let rel = self.containers[cursor..]
                        .binary_search_by_key(&key, |c| c.key)
                        .expect("verified all prefix keys are present");
                    cursor + rel
                };
                cursor = idx + 1;

                union_container_assign_with_reader(
                    &mut self.containers[idx],
                    cardinality,
                    is_run,
                    &mut other,
                )?;
            }

            let suffix = &descriptions[tail_start..];
            if !suffix.is_empty() {
                self.containers.reserve(suffix.len());
                for (offset, &[key, len_minus_one]) in suffix.iter().enumerate() {
                    let i = tail_start + offset;
                    let cardinality = u64::from(len_minus_one) + 1;
                    let is_run = header.is_run_container(i);
                    let decoded =
                        decode_container_from_reader(key, cardinality, is_run, &mut other)?;
                    self.containers.push(decoded);
                }
            }
            return Ok(());
        }

        let new_keys = prefix_new_keys + (descriptions.len() - tail_start);
        let old = mem::take(&mut self.containers);
        let mut merged = Vec::with_capacity(old.len() + new_keys);
        let mut old_iter = old.into_iter().peekable();

        for (i, &[key, len_minus_one]) in descriptions.iter().enumerate() {
            let cardinality = u64::from(len_minus_one) + 1;
            let is_run = header.is_run_container(i);

            while old_iter.peek().is_some_and(|c| c.key < key) {
                merged.push(old_iter.next().unwrap());
            }

            if old_iter.peek().is_some_and(|c| c.key == key) {
                let mut container = old_iter.next().unwrap();
                if let Err(err) = union_container_assign_with_reader(
                    &mut container,
                    cardinality,
                    is_run,
                    &mut other,
                ) {
                    merged.push(container);
                    merged.extend(old_iter);
                    self.containers = merged;
                    return Err(err);
                }
                merged.push(container);
            } else {
                match decode_container_from_reader(key, cardinality, is_run, &mut other) {
                    Ok(decoded) => merged.push(decoded),
                    Err(err) => {
                        merged.extend(old_iter);
                        self.containers = merged;
                        return Err(err);
                    }
                }
            }
        }

        merged.extend(old_iter);
        self.containers = merged;
        Ok(())
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::RoaringBitmap;
    use proptest::prelude::*;
    use std::io::{self, Cursor, Read};

    struct ChunkedReader<'a> {
        data: &'a [u8],
        max_chunk: usize,
    }

    impl Read for ChunkedReader<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = buf.len().min(self.max_chunk).min(self.data.len());
            buf[..n].copy_from_slice(&self.data[..n]);
            self.data = &self.data[n..];
            Ok(n)
        }
    }

    fn serialize(bm: &RoaringBitmap) -> Vec<u8> {
        let mut bytes = Vec::new();
        bm.serialize_into(&mut bytes).unwrap();
        bytes
    }

    fn assert_union_parity(a: &RoaringBitmap, b: &RoaringBitmap) {
        let bytes_b = serialize(b);
        let expected = a | b;

        let out = a.union_with_serialized_unchecked(&bytes_b[..]).unwrap();
        assert_eq!(out, expected);
        assert_eq!(out.len(), expected.len());
        assert_eq!(out.internal_validate(), Ok(()));
        let rt = RoaringBitmap::deserialize_from(&serialize(&out)[..]).unwrap();
        assert_eq!(rt, expected);

        let mut assigned = a.clone();
        assigned.union_assign_with_serialized_unchecked(&bytes_b[..]).unwrap();
        assert_eq!(assigned, expected);
        assert_eq!(assigned.len(), expected.len());
        assert_eq!(assigned.internal_validate(), Ok(()));
        let rt_assigned = RoaringBitmap::deserialize_from(&serialize(&assigned)[..]).unwrap();
        assert_eq!(rt_assigned, expected);
    }

    fn make_array_bitmap(key: u32, start: u32, count: u32, step: u32) -> RoaringBitmap {
        let base = key << 16;
        let mut bm = RoaringBitmap::new();
        for i in 0..count {
            bm.insert(base + start + i * step);
        }
        assert_eq!(bm.statistics().n_array_containers, 1);
        bm
    }

    fn make_bitmap_container_bitmap(key: u32, offset: u32) -> RoaringBitmap {
        let base = key << 16;
        let mut bm = RoaringBitmap::new();
        for i in (offset..20_000).step_by(2) {
            bm.insert(base + i);
        }
        assert_eq!(bm.statistics().n_bitset_containers, 1);
        bm
    }

    fn make_run_bitmap(key: u32, ranges: &[(u32, u32)]) -> RoaringBitmap {
        let base = key << 16;
        let mut bm = RoaringBitmap::new();
        for &(s, e) in ranges {
            bm.insert_range((base + s)..=(base + e));
        }
        bm.optimize();
        assert_eq!(bm.statistics().n_run_containers, 1);
        bm
    }

    // fast count tests
    proptest! {
        #[test]
        fn intersection_with_serialized_eq_materialized_intersection(
            a in RoaringBitmap::arbitrary(),
            b in RoaringBitmap::arbitrary()
        ) {
            let mut serialized_bytes_b = Vec::new();
            b.serialize_into(&mut serialized_bytes_b).unwrap();
            let serialized_bytes_b = &serialized_bytes_b[..];

            prop_assert_eq!(a.intersection_with_serialized_unchecked(Cursor::new(serialized_bytes_b)).unwrap(), a & b);
        }

        #[test]
        fn union_with_serialized_eq_materialized_union(
            a in RoaringBitmap::arbitrary(),
            b in RoaringBitmap::arbitrary()
        ) {
            let bytes_b = serialize(&b);
            let expected = &a | &b;

            let out = a.union_with_serialized_unchecked(&bytes_b[..]).unwrap();
            prop_assert_eq!(&out, &expected);
            prop_assert_eq!(out.len(), expected.len());
            prop_assert_eq!(out.internal_validate(), Ok(()));

            let mut assigned = a.clone();
            assigned.union_assign_with_serialized_unchecked(&bytes_b[..]).unwrap();
            prop_assert_eq!(&assigned, &expected);
            prop_assert_eq!(assigned.len(), expected.len());
            prop_assert_eq!(assigned.internal_validate(), Ok(()));
        }
    }

    #[test]
    fn union_with_serialized_all_9_container_combinations() {
        let lhs_variants = [
            make_array_bitmap(0, 1, 200, 3),
            make_bitmap_container_bitmap(0, 0),
            make_run_bitmap(0, &[(10, 500), (1000, 3000), (65_000, 65_535)]),
        ];
        let rhs_variants = [
            make_array_bitmap(0, 2, 250, 3),
            make_bitmap_container_bitmap(0, 1),
            make_run_bitmap(0, &[(400, 1200), (5000, 9000)]),
        ];

        for lhs in &lhs_variants {
            for rhs in &rhs_variants {
                assert_union_parity(lhs, rhs);
            }
        }
    }

    #[test]
    fn union_with_serialized_empty_bitmaps() {
        let empty = RoaringBitmap::new();
        let non_empty: RoaringBitmap = (0..100).chain(70_000..80_000).collect();

        assert_union_parity(&empty, &empty);
        assert_union_parity(&empty, &non_empty);
        assert_union_parity(&non_empty, &empty);
    }

    #[test]
    fn union_with_serialized_cookies_and_container_counts() {
        for &count in &[1u32, 2, 3, 4, 8, 135] {
            let mut with_runs = RoaringBitmap::new();
            let mut no_runs = RoaringBitmap::new();
            for k in 0..count {
                let base = k << 16;
                with_runs.insert_range((base + 10)..=(base + 500));
                with_runs.insert(base + 65_535);
                for x in (0..60).step_by(3) {
                    no_runs.insert(base + x);
                }
            }
            with_runs.optimize();

            let run_bytes = serialize(&with_runs);
            let run_cookie = u32::from_le_bytes(run_bytes[..4].try_into().unwrap());
            assert_eq!(run_cookie as u16, SERIAL_COOKIE);

            let no_run_bytes = serialize(&no_runs);
            let no_run_cookie = u32::from_le_bytes(no_run_bytes[..4].try_into().unwrap());
            assert_eq!(no_run_cookie, SERIAL_COOKIE_NO_RUNCONTAINER);

            assert_union_parity(&no_runs, &with_runs);
            assert_union_parity(&with_runs, &no_runs);
            assert_union_parity(&with_runs, &with_runs);
            assert_union_parity(&no_runs, &no_runs);
        }
    }

    #[test]
    fn union_with_serialized_key_relationships() {
        let mut even_keys = RoaringBitmap::new();
        let mut odd_keys = RoaringBitmap::new();
        let mut superset_keys = RoaringBitmap::new();
        for k in 0..160u32 {
            let base = k << 16;
            superset_keys.insert(base + 1);
            if k % 2 == 0 {
                even_keys.insert(base + 2);
            } else {
                odd_keys.insert(base + 3);
            }
        }
        assert_union_parity(&even_keys, &odd_keys);
        assert_union_parity(&superset_keys, &even_keys);
        assert_union_parity(&even_keys, &superset_keys);
    }

    #[test]
    fn union_with_serialized_array_limit_boundaries() {
        // Small array merge (stack buffer, <= 512)
        let small_a = make_array_bitmap(0, 0, 25, 2);
        let small_b = make_array_bitmap(0, 1, 25, 2);
        assert_union_parity(&small_a, &small_b);

        // Medium array merge (stack buffer, <= 512, total <= 4096)
        let med_a = make_array_bitmap(0, 0, 300, 4);
        let med_b = make_array_bitmap(0, 2, 400, 4);
        assert_union_parity(&med_a, &med_b);

        // Large array merge (heap fallback > 512, stays <= 4096)
        let large_a = make_array_bitmap(0, 0, 1500, 4);
        let large_b = make_array_bitmap(0, 2, 1500, 4);
        assert_union_parity(&large_a, &large_b);

        // High overlap: sum > 4096, union == 4096 (stays Array)
        let overlap_a: RoaringBitmap = (0..4000).collect();
        let overlap_b: RoaringBitmap = (96..4096).collect();
        assert_union_parity(&overlap_a, &overlap_b);
        let merged = overlap_a.union_with_serialized_unchecked(&serialize(&overlap_b)[..]).unwrap();
        assert_eq!(merged.len(), ARRAY_LIMIT);
        assert_eq!(merged.statistics().n_array_containers, 1);

        // Exact promotion boundary: union == 4097 (promotes to Bitmap)
        let cross_b: RoaringBitmap = (97..4097).collect();
        assert_union_parity(&overlap_a, &cross_b);
        let promoted = overlap_a.union_with_serialized_unchecked(&serialize(&cross_b)[..]).unwrap();
        assert_eq!(promoted.len(), ARRAY_LIMIT + 1);
        assert_eq!(promoted.statistics().n_bitset_containers, 1);

        // Disjoint promotion: 3000 + 2000 = 5000 (promotes to Bitmap)
        let disj_a = make_array_bitmap(0, 0, 3000, 2);
        let disj_b = make_array_bitmap(0, 1, 2000, 2);
        assert_union_parity(&disj_a, &disj_b);
    }

    #[test]
    fn union_with_serialized_non_seekable_chunked_reader() {
        let a = make_bitmap_container_bitmap(0, 0) | make_array_bitmap(2, 0, 100, 5);
        let b = make_run_bitmap(0, &[(0, 1000)])
            | make_array_bitmap(1, 0, 50, 2)
            | make_bitmap_container_bitmap(2, 1);
        let bytes_b = serialize(&b);
        let expected = &a | &b;

        let out = a
            .union_with_serialized_unchecked(ChunkedReader { data: &bytes_b, max_chunk: 7 })
            .unwrap();
        assert_eq!(out, expected);

        let mut assigned = a.clone();
        assigned
            .union_assign_with_serialized_unchecked(ChunkedReader { data: &bytes_b, max_chunk: 7 })
            .unwrap();
        assert_eq!(assigned, expected);
    }

    #[test]
    fn union_with_serialized_full_65536_containers() {
        let mut full_bitmap: RoaringBitmap = (0..=65_535u32).collect();
        full_bitmap.remove_run_compression();
        assert_eq!(full_bitmap.len(), 65_536);
        assert_eq!(full_bitmap.statistics().n_bitset_containers, 1);

        let full_run = make_run_bitmap(0, &[(0, 65_535)]);
        assert_eq!(full_run.len(), 65_536);

        let partial_array = make_array_bitmap(0, 10, 50, 7);
        let even_half = make_bitmap_container_bitmap(0, 0)
            | (20_000..=65_535u32).filter(|x| x % 2 == 0).collect::<RoaringBitmap>();
        let odd_half = make_bitmap_container_bitmap(0, 1)
            | (20_000..=65_535u32).filter(|x| x % 2 == 1).collect::<RoaringBitmap>();
        assert_eq!((&even_half | &odd_half).len(), 65_536);

        assert_union_parity(&full_bitmap, &partial_array);
        assert_union_parity(&partial_array, &full_bitmap);
        assert_union_parity(&full_run, &partial_array);
        assert_union_parity(&partial_array, &full_run);
        assert_union_parity(&full_bitmap, &full_run);
        assert_union_parity(&full_run, &full_bitmap);
        assert_union_parity(&even_half, &odd_half);
    }

    #[test]
    fn union_assign_with_serialized_append_only_avoids_rebuilding() {
        let mut acc = RoaringBitmap::new();
        let mut expected = RoaringBitmap::new();
        let mut cap_changes = 0usize;
        let mut prev_cap = acc.containers.capacity();

        for key in 0u16..500 {
            let mut part = RoaringBitmap::new();
            part.insert((u32::from(key) << 16) | 7);
            let bytes = serialize(&part);
            acc.union_assign_with_serialized_unchecked(&bytes[..]).unwrap();
            expected |= &part;

            let cap = acc.containers.capacity();
            if cap != prev_cap {
                cap_changes += 1;
                prev_cap = cap;
            }
        }

        assert_eq!(acc, expected);
        assert_eq!(acc.internal_validate(), Ok(()));
        // Amortized Vec growth should reallocate O(log N) times, not once per append.
        assert!(cap_changes <= 15, "expected amortized growth, got {cap_changes} reallocations");

        // Also verify existing prefix + trailing suffix in one call appends in place.
        let mut mixed = make_array_bitmap(0, 0, 10, 2) | make_array_bitmap(2, 0, 10, 2);
        let rhs = make_array_bitmap(2, 1, 10, 3) | make_array_bitmap(5, 0, 10, 2);
        mixed.containers.reserve(8);
        let ptr_before = mixed.containers.as_ptr();
        mixed.union_assign_with_serialized_unchecked(&serialize(&rhs)[..]).unwrap();
        assert_eq!(mixed.containers.as_ptr(), ptr_before);
        assert_eq!(mixed, make_array_bitmap(0, 0, 10, 2) | make_array_bitmap(2, 0, 10, 2) | rhs);
    }

    #[test]
    fn union_with_serialized_malformed_and_truncated_inputs() {
        let base_bitmap = make_bitmap_container_bitmap(0, 0) | make_array_bitmap(4, 0, 100, 2);

        let compact_cases = [
            serialize(&make_array_bitmap(0, 1, 100, 3)),
            serialize(&make_run_bitmap(0, &[(10, 500), (1000, 2000)])),
            serialize(&make_run_bitmap(5, &[(0, 100)])),
            // Existing key (0) + trailing new key (5) exercises the append-only fast path.
            serialize(&(make_array_bitmap(0, 1, 10, 3) | make_array_bitmap(5, 0, 10, 2))),
            // Existing key (0) + interleaved new key (2) exercises the full merge rebuild path.
            serialize(&(make_array_bitmap(0, 1, 10, 3) | make_array_bitmap(2, 0, 10, 2))),
        ];

        for valid in &compact_cases {
            for cut in 0..valid.len() {
                let prefix = &valid[..cut];
                assert!(base_bitmap.union_with_serialized_unchecked(prefix).is_err());

                let mut assigned = base_bitmap.clone();
                assert!(assigned.union_assign_with_serialized_unchecked(prefix).is_err());
                assert_eq!(assigned.internal_validate(), Ok(()));
                assert!(base_bitmap.is_subset(&assigned));
            }
        }

        // Targeted header and chunk-boundary cuts on 8 KiB bitmap payloads.
        for bitmap_case in [
            serialize(&make_bitmap_container_bitmap(0, 1)),
            serialize(&(make_bitmap_container_bitmap(0, 1) | make_bitmap_container_bitmap(5, 0))),
            serialize(&(make_bitmap_container_bitmap(0, 1) | make_bitmap_container_bitmap(2, 0))),
        ] {
            let mut cuts: Vec<usize> = (0..32).collect();
            for chunk in 1..=8usize {
                let pos = 16 + chunk * 1024;
                cuts.extend([pos - 1, pos, pos + 1]);
            }
            cuts.push(bitmap_case.len() - 1);
            for cut in cuts.into_iter().filter(|&c| c < bitmap_case.len()) {
                let prefix = &bitmap_case[..cut];
                assert!(base_bitmap.union_with_serialized_unchecked(prefix).is_err());

                let mut assigned = base_bitmap.clone();
                assert!(assigned.union_assign_with_serialized_unchecked(prefix).is_err());
                assert_eq!(assigned.internal_validate(), Ok(()));
                assert!(base_bitmap.is_subset(&assigned));
            }
        }

        // Bad cookie
        let bad_cookie = [0xFFu8; 8];
        assert!(base_bitmap.union_with_serialized_unchecked(&bad_cookie[..]).is_err());

        // Oversized container count (> 65536)
        let mut huge_count = Vec::new();
        huge_count.extend_from_slice(&SERIAL_COOKIE_NO_RUNCONTAINER.to_le_bytes());
        huge_count.extend_from_slice(&u32::MAX.to_le_bytes());
        assert!(base_bitmap.union_with_serialized_unchecked(&huge_count[..]).is_err());

        // Unsorted / duplicate container keys
        let mut unsorted = Vec::new();
        unsorted.extend_from_slice(&SERIAL_COOKIE_NO_RUNCONTAINER.to_le_bytes());
        unsorted.extend_from_slice(&2u32.to_le_bytes());
        unsorted.extend_from_slice(&5u16.to_le_bytes());
        unsorted.extend_from_slice(&0u16.to_le_bytes());
        unsorted.extend_from_slice(&5u16.to_le_bytes());
        unsorted.extend_from_slice(&0u16.to_le_bytes());
        unsorted.extend_from_slice(&0u32.to_le_bytes());
        unsorted.extend_from_slice(&0u32.to_le_bytes());
        assert!(base_bitmap.union_with_serialized_unchecked(&unsorted[..]).is_err());

        // Run container with zero runs
        let mut zero_runs = Vec::new();
        zero_runs.extend_from_slice(&(u32::from(SERIAL_COOKIE)).to_le_bytes());
        zero_runs.push(1u8); // container 0 is run
        zero_runs.extend_from_slice(&0u16.to_le_bytes()); // key 0
        zero_runs.extend_from_slice(&0u16.to_le_bytes()); // card 1
        zero_runs.extend_from_slice(&0u16.to_le_bytes()); // n_runs = 0
        assert!(base_bitmap.union_with_serialized_unchecked(&zero_runs[..]).is_err());

        // Overflowing run: start + len > u16::MAX
        let mut overflow_run = Vec::new();
        overflow_run.extend_from_slice(&(u32::from(SERIAL_COOKIE)).to_le_bytes());
        overflow_run.push(1u8); // container 0 is run
        overflow_run.extend_from_slice(&0u16.to_le_bytes()); // key 0
        overflow_run.extend_from_slice(&10u16.to_le_bytes()); // card 11
        overflow_run.extend_from_slice(&1u16.to_le_bytes()); // n_runs = 1
        overflow_run.extend_from_slice(&65_530u16.to_le_bytes()); // start
        overflow_run.extend_from_slice(&20u16.to_le_bytes()); // len -> 65550 > u16::MAX
        assert!(base_bitmap.union_with_serialized_unchecked(&overflow_run[..]).is_err());
        let mut assigned = base_bitmap.clone();
        assert!(assigned.union_assign_with_serialized_unchecked(&overflow_run[..]).is_err());
        assert_eq!(assigned.internal_validate(), Ok(()));
    }

    #[test]
    fn union_with_serialized_rollup_1800_dense_and_sparse() {
        // Dense 10k rollup (1,800 bitmaps with runs)
        let mut dense_serialized = Vec::with_capacity(1800);
        for i in 0..1800u32 {
            let mut bm = RoaringBitmap::new();
            let start = (i * 5) % 9500;
            bm.insert_range(start..=(start + 400));
            bm.insert((i * 13) % 10_000);
            if i % 7 == 0 {
                bm.optimize();
            }
            dense_serialized.push(serialize(&bm));
        }

        let mut expected_dense = RoaringBitmap::new();
        let mut actual_dense = RoaringBitmap::new();
        for bytes in &dense_serialized {
            expected_dense |= RoaringBitmap::deserialize_unchecked_from(&bytes[..]).unwrap();
            actual_dense.union_assign_with_serialized_unchecked(&bytes[..]).unwrap();
        }
        assert_eq!(actual_dense, expected_dense);
        assert_eq!(actual_dense.len(), expected_dense.len());
        assert_eq!(actual_dense.internal_validate(), Ok(()));
        assert_eq!(
            RoaringBitmap::deserialize_from(&serialize(&actual_dense)[..]).unwrap(),
            expected_dense
        );

        // Sparse 50M rollup (1,800 bitmaps with runs)
        let mut sparse_serialized = Vec::with_capacity(1800);
        for i in 0..1800u32 {
            let mut bm = RoaringBitmap::new();
            let mut x = i.wrapping_mul(2654435761);
            for _ in 0..30 {
                x = x.wrapping_mul(1664525).wrapping_add(1013904223);
                bm.insert(x % 50_000_000);
            }
            if i % 5 == 0 {
                let run_start = (i * 27_777) % 49_990_000;
                bm.insert_range(run_start..=(run_start + 50));
                bm.optimize();
            }
            sparse_serialized.push(serialize(&bm));
        }

        let mut expected_sparse = RoaringBitmap::new();
        let mut actual_sparse = RoaringBitmap::new();
        for bytes in &sparse_serialized {
            expected_sparse |= RoaringBitmap::deserialize_unchecked_from(&bytes[..]).unwrap();
            actual_sparse.union_assign_with_serialized_unchecked(&bytes[..]).unwrap();
        }
        assert_eq!(actual_sparse, expected_sparse);
        assert_eq!(actual_sparse.len(), expected_sparse.len());
        assert_eq!(actual_sparse.internal_validate(), Ok(()));
        assert_eq!(
            RoaringBitmap::deserialize_from(&serialize(&actual_sparse)[..]).unwrap(),
            expected_sparse
        );
    }
}
