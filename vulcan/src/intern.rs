//! Interning with a fixed capacity.
//!
//! Interning stores each distinct value once and hands out a small handle. Comparing or hashing
//! two handles is then a single integer or pointer operation, whatever the size of the value.
//! Compilers typically intern every identifier into a 4-byte `Symbol`, and their types into
//! pointer-identity handles.
//!
//! - [`Symbol`] and [`Interner`]: string interning with `u32` handles.
//! - [`Interned`]: a reference whose equality and hash use the address, for values interned in an
//!   arena.
//! - [`SliceInterner`]: interns `[Value]` lists in an arena, looking them up by borrowed slice so a
//!   hit allocates nothing.
//! - [`FlaggedInterner`]: interns values together with flags computed once at insertion, so
//!   properties like "contains an error" are a bit test instead of a walk.
//! - [`symbols!`](crate::symbols): well-known symbols as `const`s, so keyword checks are integer
//!   comparisons.
//!
//! Every interner stores its values in an arena it borrows, and gets its entry capacity at
//! construction: its table is allocated once, and inserting past the capacity is a programmer
//! error that crashes. An arena with a fixed capacity
//! ([`with_fixed_capacity`](crate::arena::BumpExtension::with_fixed_capacity)) bounds the bytes
//! too.
//!
//! ```
//! use vulcan::{
//!     arena::{Bump, BumpExtension as _},
//!     intern::Interner,
//! };
//!
//! let arena = Bump::with_fixed_capacity(1024);
//! let mut interner = Interner::with_capacity(&arena, 16);
//! let first = interner.intern("transfer");
//! let again = interner.intern("transfer");
//! assert_eq!(first, again);
//! assert_eq!(interner.resolve(first), "transfer");
//! assert_eq!(size_of::<Option<vulcan::intern::Symbol>>(), 4);
//! ```

use crate::{
    arena::{Bump, BumpExtension as _},
    collect::{CollectAndApply as _, INLINE_ITEM_COUNT},
    convert::{u32_from_usize, usize_from_u32},
};
use core::{
    borrow::Borrow,
    cmp::Ordering,
    fmt,
    hash::{BuildHasher as _, Hash, Hasher},
    mem,
    ops::Deref,
    ptr,
};
use rustc_hash::FxBuildHasher;

crate::newtype_index! {
    /// A handle to a string stored in an [`Interner`].
    ///
    /// Only meaningful together with the interner that produced it.
    pub struct Symbol;
}

// A handle is the point of interning: it must stay as small as an integer and a pointer.
crate::static_assert_size!(Option<Symbol>, 4);
crate::static_assert_size!(Interned<'static, u8>, size_of::<&u8>());
crate::static_assert_size!(Option<Interned<'static, u8>>, size_of::<&u8>());

// Interners take a `u32` capacity, so every index below it must make a valid symbol.
const _: () =
    assert!(Symbol::INDEX_MAX >= u32::MAX - 1, "every index below a capacity is a symbol");

/// A string interner that maps each distinct string to a [`Symbol`].
///
/// The strings live in a borrowed arena. An open-addressing table, allocated once with at least
/// twice as many slots as the capacity, maps each string to its symbol. A slot holds the key of
/// its string next to the symbol, and the key of a string of at most 16 bytes is the string
/// itself: a hit on an identifier compares three integers and follows no pointer. A list in
/// insertion order maps a symbol back to its string, so resolving it is an index.
#[derive(Debug, Clone)]
pub struct Interner<'arena> {
    /// The arena that holds the bytes of every string.
    arena: &'arena Bump,
    /// The table: a power-of-two number of slots, of which at most half are taken, so every
    /// probe ends on an empty slot.
    slots: Vec<InternerSlot>,
    /// The interned strings, in insertion order: the string of a symbol is at its index.
    strings: Vec<&'arena str>,
    /// The number of distinct strings the interner may hold.
    capacity: u32,
}

/// The longest string whose key holds every one of its bytes.
const INTERNER_KEY_INLINE_SIZE_BYTES_MAX: usize = 16;

/// Odd constants that the hash of a key mixes in: the digits of pi, as in `wyhash`.
const INTERNER_SEED_HEAD: u64 = 0x243f_6a88_85a3_08d3;
/// The second constant, see [`INTERNER_SEED_HEAD`].
const INTERNER_SEED_TAIL: u64 = 0x1319_8a2e_0370_7344;

/// What the table hashes and compares in place of a string.
///
/// For a string of at most 16 bytes the key holds every byte, so two equal keys are two equal
/// strings. For a longer string the tail is a digest of all its bytes, and equal keys are then
/// confirmed by comparing the strings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct InternerKey {
    /// The first bytes of the string: 8 of them, or 4, or all of a string of at most 3 bytes.
    head: u64,
    /// The last bytes of a string of at most 16 bytes, or a digest of a longer string.
    tail: u64,
    /// The length of the string, in bytes.
    length: u32,
}

/// A slot of the table of an [`Interner`]: the key of a string and the symbol it was given.
#[derive(Debug, Clone, Copy)]
struct InternerSlot {
    /// The head of the key of the string, zero in an empty slot.
    head: u64,
    /// The tail of the key of the string, zero in an empty slot.
    tail: u64,
    /// The length of the string, in bytes, zero in an empty slot.
    length: u32,
    /// The count of symbols up to and including this one, its index plus one. Zero marks an
    /// empty slot, so a new table is zeroed memory.
    symbol_count: u32,
}

// A slot is three words, so a table of 1 024 slots fits in the first-level cache.
crate::static_assert_size!(InternerSlot, 24);

/// The result of probing the table for a key.
#[derive(Debug, Clone, Copy)]
enum InternerProbe {
    /// The string is interned, with this symbol.
    Found(Symbol),
    /// The string is not interned: the probe ended on this empty slot.
    Vacant(u32),
}

impl<'arena> Interner<'arena> {
    /// Creates an empty interner that stores strings in `arena` and allocates its table for
    /// `capacity` strings.
    ///
    /// # Panics
    ///
    /// Panics if `capacity` is zero: an interner that can hold nothing is a configuration error.
    /// Panics if `capacity` is above `2^30`, since the table has twice as many slots.
    #[must_use = "an interner that is never used wastes its allocation"]
    pub fn with_capacity(arena: &'arena Bump, capacity: u32) -> Self {
        assert!(capacity > 0, "an interner needs a capacity of at least one string");
        assert!(capacity <= 1 << 30_u32, "the slots of the table are counted in `u32`");
        let slot_count = (capacity * 2).next_power_of_two();
        let empty = InternerSlot { head: 0, tail: 0, length: 0, symbol_count: 0 };
        let slots = vec![empty; usize_from_u32(slot_count)];
        let strings = Vec::with_capacity(usize_from_u32(capacity));
        assert!(slots.len() >= usize_from_u32(capacity) * 2, "at most half of the slots are taken");
        assert!(slots.first().is_some_and(|slot| slot.symbol_count == 0), "new slots are empty");
        assert!(strings.capacity() >= usize_from_u32(capacity), "the list covers the capacity");
        Self { arena, slots, strings, capacity }
    }

    /// Creates an interner for `capacity` strings, pre-filled with `strings`, so that well-known
    /// symbols (keywords) get stable, predictable values in declaration order.
    ///
    /// # Panics
    ///
    /// Panics if `strings` holds a duplicate, since every later symbol would be numbered one off,
    /// or more strings than `capacity`.
    #[must_use = "an interner that is never used wastes its allocation"]
    pub fn prefilled(arena: &'arena Bump, capacity: u32, strings: &[&str]) -> Self {
        assert!(
            strings.len() <= usize_from_u32(capacity),
            "the prefilled strings fit in the capacity"
        );
        let mut interner = Self::with_capacity(arena, capacity);
        for (position, string) in strings.iter().enumerate() {
            let symbol = interner.intern(string);
            assert_eq!(
                usize_from_u32(symbol.as_u32()),
                position,
                "duplicate prefilled string `{string}`"
            );
        }
        assert_eq!(interner.strings.len(), strings.len(), "one symbol per prefilled string");
        interner
    }

    /// Returns the symbol for `string`, inserting it if needed.
    ///
    /// Copies the string into the arena only the first time it is seen.
    ///
    /// # Panics
    ///
    /// Panics if `string` is new and the interner already holds `capacity` strings, or if the
    /// arena has no room left for it.
    #[inline]
    #[track_caller]
    pub fn intern(&mut self, string: &str) -> Symbol {
        // The common case, a known string of at most 16 bytes, is a leaf: it calls nothing and
        // keeps its key in registers, so it is inlined into the caller's loop. Handing the key or
        // the empty slot to the rare path, to save it a second probe, made a hit a third slower.
        let key = interner_key(string.as_bytes());
        let found = if string.len() <= INTERNER_KEY_INLINE_SIZE_BYTES_MAX {
            interner_probe_inline(&self.slots, &key)
        } else {
            match interner_probe(&self.slots, &self.strings, &key, string) {
                InternerProbe::Found(symbol) => Some(symbol),
                InternerProbe::Vacant(_) => None,
            }
        };
        match found {
            Some(symbol) => {
                // The probe has compared the keys, which hold every byte of the string: comparing
                // the strings again would double the cost of a hit and check nothing new.
                assert!(symbol.as_u32() < self.capacity, "a found symbol lies within the capacity");
                symbol
            }
            None => self.intern_rare(string),
        }
    }

    /// Interns a string that is new or longer than 16 bytes.
    ///
    /// Out of line: comparing long strings and inserting call other functions, which would make
    /// every caller of [`intern`](Self::intern) save registers on the common path too.
    #[inline(never)]
    #[track_caller]
    fn intern_rare(&mut self, string: &str) -> Symbol {
        let key = interner_key(string.as_bytes());
        match interner_probe(&self.slots, &self.strings, &key, string) {
            InternerProbe::Found(symbol) => {
                assert!(symbol.as_u32() < self.capacity, "a found symbol lies within the capacity");
                symbol
            }
            InternerProbe::Vacant(slot_index) => self.intern_rare_missing(string, &key, slot_index),
        }
    }

    /// Copies a string seen for the first time into the arena and gives it the next symbol.
    ///
    /// Cold: a hit is the common case.
    #[cold]
    #[track_caller]
    fn intern_rare_missing(&mut self, string: &str, key: &InternerKey, slot_index: u32) -> Symbol {
        assert!(self.len() < self.capacity, "the interner is full");
        // A fixed arena refuses what does not fit: one check, where asking it for its size
        // before and after would walk its chunks twice for every new string.
        let allocated = self.arena.try_alloc_str(string);
        assert!(allocated.is_ok(), "the arena has room for it");
        let Ok(copy) = allocated else {
            unreachable!("checked above: the allocation succeeded");
        };
        let stored: &'arena str = copy;
        assert_eq!(stored.len(), string.len(), "the arena copy has every byte of the input");
        let symbol = Symbol::from_u32(u32_from_usize(self.strings.len()));
        // Checked before the push, so that the compiler sees the list has room and leaves the
        // call that would grow it out.
        assert!(self.strings.len() < self.strings.capacity(), "the list never reallocates");
        self.strings.push(stored);
        let slot = &mut self.slots[usize_from_u32(slot_index)];
        assert_eq!(slot.symbol_count, 0, "a new string takes an empty slot");
        *slot = InternerSlot {
            head: key.head,
            tail: key.tail,
            length: key.length,
            symbol_count: symbol.as_u32() + 1,
        };
        assert!(self.strings.len() * 2 <= self.slots.len(), "at most half of the slots are taken");
        symbol
    }

    /// Returns the symbol for `string` if it was already interned.
    ///
    /// # Panics
    ///
    /// Panics if the table and the list disagree on a symbol, a broken invariant.
    #[inline]
    #[must_use = "a lookup has no side effect"]
    pub fn get(&self, string: &str) -> Option<Symbol> {
        let key = interner_key(string.as_bytes());
        let found = if string.len() <= INTERNER_KEY_INLINE_SIZE_BYTES_MAX {
            interner_probe_inline(&self.slots, &key)
        } else {
            match interner_probe(&self.slots, &self.strings, &key, string) {
                InternerProbe::Found(symbol) => Some(symbol),
                InternerProbe::Vacant(_) => None,
            }
        };
        let symbol = found?;
        let index = usize_from_u32(symbol.as_u32());
        assert!(index < self.strings.len(), "a found symbol has a string");
        assert_eq!(self.strings[index].len(), string.len(), "the symbol indexes its own string");
        Some(symbol)
    }

    /// Returns the string behind `symbol`.
    ///
    /// # Panics
    ///
    /// Panics if `symbol` was produced by another interner with more strings.
    #[inline]
    #[must_use = "resolving has no side effect"]
    #[track_caller]
    pub fn resolve(&self, symbol: Symbol) -> &'arena str {
        let index = usize_from_u32(symbol.as_u32());
        // The one check a read needs: asking the arena for its size here would cost more than
        // the read itself.
        assert!(index < self.strings.len(), "the symbol comes from this interner");
        self.strings[index]
    }

    /// Returns the number of distinct strings.
    ///
    /// # Panics
    ///
    /// Panics if the interner holds more strings than its capacity, a broken invariant.
    #[inline]
    #[must_use = "reading the length has no side effect"]
    pub fn len(&self) -> u32 {
        let string_count = u32_from_usize(self.strings.len());
        assert!(string_count <= self.capacity, "the interner stays within its capacity");
        string_count
    }

    /// Returns the number of distinct strings the interner may hold.
    ///
    /// # Panics
    ///
    /// Panics if the table lost its allocation, a broken invariant.
    #[inline]
    #[must_use = "reading the capacity has no side effect"]
    pub fn capacity(&self) -> u32 {
        assert!(self.capacity > 0, "the capacity was checked at construction");
        assert!(
            self.slots.len() >= usize_from_u32(self.capacity) * 2,
            "the table keeps its allocation"
        );
        assert!(
            self.strings.capacity() >= usize_from_u32(self.capacity),
            "the list keeps its allocation"
        );
        self.capacity
    }

    /// Returns `true` if no string was interned.
    ///
    /// # Panics
    ///
    /// Panics if the length disagrees with the table, a broken invariant.
    #[inline]
    #[must_use = "reading the length has no side effect"]
    pub fn is_empty(&self) -> bool {
        let empty = self.strings.is_empty();
        if empty {
            assert_eq!(self.len(), 0, "an empty interner holds no string");
        } else {
            assert!(self.len() > 0, "a non-empty interner holds a string");
        }
        empty
    }
}

/// Returns the key of the string made of `bytes`.
///
/// The branches read fixed-size chunks at both ends of the string, which overlap in the middle: a
/// string of 8 to 16 bytes is two loads of 8 bytes, whatever its length.
///
/// # Panics
///
/// Panics if the string is longer than `u32::MAX` bytes, which no arena of this crate holds.
#[inline]
fn interner_key(bytes: &[u8]) -> InternerKey {
    let length = u32_from_usize(bytes.len());
    if let Some(&first) = bytes.first_chunk::<8>() {
        let Some(&last) = bytes.last_chunk::<8>() else {
            unreachable!("a string with eight first bytes has eight last bytes")
        };
        let head = u64::from_le_bytes(first);
        if bytes.len() <= INTERNER_KEY_INLINE_SIZE_BYTES_MAX {
            InternerKey { head, tail: u64::from_le_bytes(last), length }
        } else {
            InternerKey { head, tail: interner_key_digest(bytes), length }
        }
    } else {
        let (head, tail) = interner_key_short(bytes);
        InternerKey { head, tail, length }
    }
}

/// Returns the head and the tail of the key of a string of at most 7 bytes.
///
/// A string of 4 to 7 bytes is its first 4 bytes and its last 4, which overlap; a shorter one
/// fits in the head.
#[inline]
fn interner_key_short(bytes: &[u8]) -> (u64, u64) {
    assert!(bytes.len() < 8, "a longer string is read 8 bytes at a time");
    if let Some(&first) = bytes.first_chunk::<4>() {
        let Some(&last) = bytes.last_chunk::<4>() else {
            unreachable!("a string with four first bytes has four last bytes")
        };
        (u64::from(u32::from_le_bytes(first)), u64::from(u32::from_le_bytes(last)))
    } else {
        let head = match *bytes {
            [] => 0,
            [first] => u32::from(first),
            [first, second] => u32::from_le_bytes([first, second, 0, 0]),
            [first, second, third] => u32::from_le_bytes([first, second, third, 0]),
            _ => unreachable!("a string without four first bytes has at most three"),
        };
        (u64::from(head), 0)
    }
}

/// Returns a digest of every byte of a string too long for its key to hold: the tail of the key.
///
/// Sixteen bytes per multiplication, one half in each factor, so a string of 33 bytes costs
/// three multiplications in a row and not five. Inlined into the one function that calls it,
/// which is itself out of line: identifiers are short.
#[inline]
fn interner_key_digest(bytes: &[u8]) -> u64 {
    assert!(bytes.len() > INTERNER_KEY_INLINE_SIZE_BYTES_MAX, "a short string is its own key");
    let (chunks, _rest) = bytes.as_chunks::<16>();
    assert!(!chunks.is_empty(), "a string of more than 16 bytes has a whole chunk");
    // Each chunk is folded with its own seed and the results are combined, so no fold waits for
    // the one before it: the processor runs the multiplications side by side. The seed turns
    // with the position, so two chunks that trade places give another digest.
    let mut seed = INTERNER_SEED_TAIL;
    let mut digest = 0_u64;
    for &chunk in chunks {
        digest ^= interner_key_digest_fold(seed, chunk);
        seed = seed.rotate_left(23);
    }
    // The last 16 bytes cover the rest, which is shorter than a chunk, and overlap the last
    // chunk.
    let Some(&last) = bytes.last_chunk::<16>() else {
        unreachable!("a string of more than 16 bytes has sixteen last bytes")
    };
    digest ^ interner_key_digest_fold(seed, last)
}

/// Folds 16 bytes into a digest: the first 8 with the digest in one factor, the last 8 in the
/// other.
#[inline]
fn interner_key_digest_fold(digest: u64, chunk: [u8; 16]) -> u64 {
    let (halves, _rest) = chunk.as_chunks::<8>();
    let &[low, high] = halves else { unreachable!("sixteen bytes are two halves of eight") };
    interner_fold(Factors {
        left: digest ^ u64::from_le_bytes(low),
        right: INTERNER_SEED_HEAD ^ u64::from_le_bytes(high),
    })
}

/// The two factors of a folded multiplication.
#[derive(Debug, Clone, Copy)]
struct Factors {
    /// The first factor.
    left: u64,
    /// The second factor.
    right: u64,
}

/// The number of slots of a bucket of a [`ProbeSet`].
const PROBE_SET_BUCKET_SLOT_COUNT: usize = 4;

/// The tags of a bucket of a [`ProbeSet`]: zero marks an empty slot.
type ProbeSetTags = [u32; PROBE_SET_BUCKET_SLOT_COUNT];

/// A set with a fixed number of slots, in buckets of four: what the interners of values and of
/// lists look their entries up in.
///
/// A slot has a tag, 32 bits of the hash of its entry that are never zero, and the entry. A
/// lookup compares the four tags of a bucket at once, which are in the table, and only then
/// an entry, which is behind a reference: a hit reads one bucket and one entry, with no branch
/// that depends on where in the bucket the entry is. At most half of the slots are taken, so a
/// full bucket, which sends the lookup to the next one, is rare.
#[derive(Debug)]
struct ProbeSet<Entry> {
    /// The tags, bucket by bucket.
    tags: Vec<ProbeSetTags>,
    /// The entries, in the slots of their tags.
    entries: Vec<[Option<Entry>; PROBE_SET_BUCKET_SLOT_COUNT]>,
    /// The number of entries.
    entry_count: u32,
}

/// Where a value missing from a [`ProbeSet`] belongs: the hash it was looked up with and the
/// empty slot the lookup ended on.
#[derive(Debug, Clone, Copy)]
struct ProbeSetVacancy {
    /// The hash of the value.
    hash: u64,
    /// The index of the bucket of the empty slot.
    bucket_index: u32,
    /// The index of the empty slot in its bucket.
    slot: u32,
}

impl<Entry> ProbeSet<Entry>
where
    Entry: Copy,
{
    /// Creates an empty set for up to `capacity` entries.
    fn with_capacity(capacity: u32) -> Self {
        assert!(capacity > 0, "a set holds at least one entry");
        assert!(capacity <= 1 << 30_u32, "the slots of the table are counted in `u32`");
        let bucket_count = usize_from_u32(capacity.div_ceil(2).next_power_of_two());
        let set = Self {
            tags: vec![[0; PROBE_SET_BUCKET_SLOT_COUNT]; bucket_count],
            entries: vec![[None; PROBE_SET_BUCKET_SLOT_COUNT]; bucket_count],
            entry_count: 0,
        };
        assert!(set.tags.len().is_power_of_two(), "a hash picks a bucket with a mask");
        assert_eq!(set.tags.len(), set.entries.len(), "one bucket of entries per bucket of tags");
        assert_eq!(set.len(), 0, "a new set holds nothing");
        assert!(
            set.tags.len() * PROBE_SET_BUCKET_SLOT_COUNT >= usize_from_u32(capacity) * 2,
            "at most half of the slots are taken"
        );
        set
    }

    /// Returns the number of entries.
    #[inline]
    const fn len(&self) -> u32 {
        self.entry_count
    }

    /// Returns the entry with this hash that `matches` accepts, or else the empty slot where
    /// it belongs.
    #[expect(
        clippy::inline_always,
        reason = "measured: out of line, a hit takes half as long again"
    )]
    #[inline(always)]
    fn find<Matches>(&self, hash: u64, matches: Matches) -> Result<Entry, ProbeSetVacancy>
    where
        Matches: Fn(&Entry) -> bool,
    {
        assert!(!self.tags.is_empty(), "a set has at least one bucket");
        assert_eq!(self.tags.len(), self.entries.len(), "one bucket of entries per bucket of tags");
        let bucket_mask = self.tags.len() - 1;
        let Ok(start) = usize::try_from(hash >> 32_u32) else {
            unreachable!("the high half of 64 bits fits in a `usize`")
        };
        let tag = probe_set_tag(hash);
        for probe in 0..self.tags.len() {
            let bucket_index = start.wrapping_add(probe) & bucket_mask;
            let tags = self.tags[bucket_index];
            let same = find_tags_equal(tags, tag);
            if let Some(found) = find_among(&self.entries[bucket_index], same, &matches) {
                return Ok(found);
            }
            let empty = find_tags_equal(tags, 0);
            if empty != 0 {
                return Err(ProbeSetVacancy {
                    hash,
                    bucket_index: u32_from_usize(bucket_index),
                    slot: empty.trailing_zeros(),
                });
            }
        }
        unreachable!("at most half of the slots are taken, so a probe ends on an empty slot")
    }

    /// Stores `entry` in the empty slot that [`find`](Self::find) returned for its hash.
    fn insert(&mut self, vacancy: ProbeSetVacancy, entry: Entry) {
        let slot_count = self.tags.len() * PROBE_SET_BUCKET_SLOT_COUNT;
        assert!(usize_from_u32(self.entry_count) * 2 < slot_count, "the set has room");
        let (bucket_index, slot) =
            (usize_from_u32(vacancy.bucket_index), usize_from_u32(vacancy.slot));
        assert!(bucket_index < self.tags.len(), "the vacancy comes from this set");
        assert!(slot < PROBE_SET_BUCKET_SLOT_COUNT, "a bucket has four slots");
        let tag = &mut self.tags[bucket_index][slot];
        assert!(*tag == 0, "a new entry takes an empty slot");
        *tag = probe_set_tag(vacancy.hash);
        let stored = &mut self.entries[bucket_index][slot];
        assert!(stored.is_none(), "an empty slot holds no entry");
        *stored = Some(entry);
        self.entry_count += 1;
        assert!(usize_from_u32(self.entry_count) * 2 <= slot_count, "half the slots stay empty");
    }
}

/// Returns the first entry that `matches` accepts among the slots of a bucket whose bit is set
/// in `same`.
#[inline]
fn find_among<Entry, Matches>(
    entries: &[Option<Entry>; PROBE_SET_BUCKET_SLOT_COUNT],
    same: u32,
    matches: &Matches,
) -> Option<Entry>
where
    Entry: Copy,
    Matches: Fn(&Entry) -> bool,
{
    assert!(same < 1 << PROBE_SET_BUCKET_SLOT_COUNT, "one bit per slot of the bucket");
    let mut left = same;
    // Bounded: every round clears one of the four bits.
    for _ in 0..PROBE_SET_BUCKET_SLOT_COUNT {
        if left == 0 {
            return None;
        }
        let found = entries[usize_from_u32(left.trailing_zeros())].filter(matches);
        if found.is_some() {
            return found;
        }
        left &= left - 1;
    }
    assert_eq!(left, 0, "four rounds clear four bits");
    None
}

/// Returns the tag of a hash: its low half, never zero.
#[inline]
fn probe_set_tag(hash: u64) -> u32 {
    let Ok(low) = u32::try_from(hash & u64::from(u32::MAX)) else {
        unreachable!("the low half of 64 bits is 32 bits")
    };
    let tag = low | 1;
    assert!(tag != 0, "zero marks an empty slot");
    tag
}

/// Returns one bit per slot of a bucket whose tag is `tag`, the first slot in the lowest bit.
#[inline]
fn find_tags_equal(tags: ProbeSetTags, tag: u32) -> u32 {
    let equal = u32::from(tags[0] == tag) |
        (u32::from(tags[1] == tag) << 1_u32) |
        (u32::from(tags[2] == tag) << 2_u32) |
        (u32::from(tags[3] == tag) << 3_u32);
    assert!(equal < 1 << PROBE_SET_BUCKET_SLOT_COUNT, "one bit per slot of the bucket");
    equal
}

/// Returns the hash of `value` for a [`ProbeSet`]: the high half picks the bucket, the low
/// half is the tag. The hasher leaves its best bits lowest, hence the rotation.
#[inline]
fn probe_set_hash<Value>(value: &Value) -> u64
where
    Value: Hash + ?Sized,
{
    FxBuildHasher.hash_one(value).rotate_left(32)
}

/// Multiplies two 64-bit factors into 128 bits and folds the two halves together, so that every
/// bit of both factors reaches every bit of the result.
#[inline]
fn interner_fold(factors: Factors) -> u64 {
    interner_fold_halves(factors.left.carrying_mul(factors.right, 0))
}

/// Returns the low and the high half of a 128-bit product, combined into 64 bits.
#[inline]
const fn interner_fold_halves((low, high): (u64, u64)) -> u64 {
    low ^ high
}

/// Looks the key of a string of at most 16 bytes up in `slots`, and returns its symbol if the
/// string is interned.
///
/// The hot loop of [`Interner::intern`], over a plain slice. Linear probing: the slots after the
/// one the hash picks are read in order, and they share its cache line or the next. Equal keys
/// are equal strings here, so the loop reads nothing but the table.
#[inline]
fn interner_probe_inline(slots: &[InternerSlot], key: &InternerKey) -> Option<Symbol> {
    assert!(slots.len().is_power_of_two(), "the slot count is a power of two");
    let slot_mask = slots.len() - 1;
    let start = interner_slot_start(key);
    for probe in 0..slots.len() {
        let slot = &slots[start.wrapping_add(probe) & slot_mask];
        if slot.symbol_count == 0 {
            return None;
        }
        if interner_slot_matches(slot, key) {
            return Some(Symbol::from_u32(slot.symbol_count - 1));
        }
    }
    unreachable!("at most half of the slots are taken, so a probe ends on an empty slot")
}

/// Two strings of one length to compare: the one a slot stores and the one looked up.
#[derive(Debug, Clone, Copy)]
struct InternerPair<'strings> {
    /// The bytes of the string of the slot.
    stored: &'strings [u8],
    /// The bytes of the string looked up.
    given: &'strings [u8],
}

/// Returns whether two strings of one length, longer than 16 bytes, hold the same bytes: 16 at
/// a time, and the last 16 once more, with no call.
#[inline]
fn interner_probe_equal(pair: &InternerPair<'_>) -> bool {
    assert_eq!(pair.stored.len(), pair.given.len(), "equal keys hold equal lengths");
    assert!(pair.given.len() > INTERNER_KEY_INLINE_SIZE_BYTES_MAX, "a short string is its key");
    let (stored_chunks, _) = pair.stored.as_chunks::<16>();
    let (given_chunks, _) = pair.given.as_chunks::<16>();
    let (Some(stored_last), Some(given_last)) =
        (pair.stored.last_chunk::<16>(), pair.given.last_chunk::<16>())
    else {
        unreachable!("a string longer than 16 bytes has 16 last bytes")
    };
    let mut difference = u128::from_le_bytes(*stored_last) ^ u128::from_le_bytes(*given_last);
    for (stored_chunk, given_chunk) in stored_chunks.iter().zip(given_chunks) {
        difference |= u128::from_le_bytes(*stored_chunk) ^ u128::from_le_bytes(*given_chunk);
    }
    difference == 0
}

/// Looks `key` up in `slots`: returns its symbol, or the empty slot where the probe ended.
///
/// The general probe, for a string of any length: a long string whose key matches a slot is
/// compared with the string of that slot.
#[inline]
fn interner_probe(
    slots: &[InternerSlot],
    strings: &[&str],
    key: &InternerKey,
    string: &str,
) -> InternerProbe {
    assert!(slots.len().is_power_of_two(), "the slot count is a power of two");
    assert!(strings.len() * 2 <= slots.len(), "at most half of the slots are taken");
    let slot_mask = slots.len() - 1;
    let start = interner_slot_start(key);
    for probe in 0..slots.len() {
        let slot_index = start.wrapping_add(probe) & slot_mask;
        let slot = &slots[slot_index];
        if slot.symbol_count == 0 {
            return InternerProbe::Vacant(u32_from_usize(slot_index));
        }
        if interner_slot_matches(slot, key) {
            let symbol = Symbol::from_u32(slot.symbol_count - 1);
            // Two long strings with one key differ only if their digests collide: compare them.
            let stored = strings[usize_from_u32(symbol.as_u32())].as_bytes();
            if interner_probe_equal(&InternerPair { stored, given: string.as_bytes() }) {
                return InternerProbe::Found(symbol);
            }
        }
    }
    unreachable!("at most half of the slots are taken, so a probe ends on an empty slot")
}

/// Returns where the probe for `key` starts, before it is reduced to the slot count: the high
/// half of the hash of the key.
#[inline]
fn interner_slot_start(key: &InternerKey) -> usize {
    let hash = interner_fold(Factors {
        left: key.head ^ INTERNER_SEED_HEAD,
        right: key.tail ^ INTERNER_SEED_TAIL ^ u64::from(key.length),
    });
    let Ok(start) = u32::try_from(hash >> 32_u32) else {
        unreachable!("the high half of 64 bits is 32 bits")
    };
    usize_from_u32(start)
}

/// Returns `true` if `slot` holds `key`. One branch for the three fields: the differences are
/// combined before they are tested.
#[inline]
fn interner_slot_matches(slot: &InternerSlot, key: &InternerKey) -> bool {
    (slot.head ^ key.head) | (slot.tail ^ key.tail) | u64::from(slot.length ^ key.length) == 0
}

/// A reference to a value that is known to be unique, so equality and hashing use its address.
///
/// Values interned in an arena (types, constant pools) are stored once; two `Interned`
/// references to equal values are then the same pointer, and comparing them never reads the
/// value. Ordering still falls back to the value, since addresses carry no meaningful order.
///
/// Modeled on `rustc_data_structures::intern::Interned`.
pub struct Interned<'arena, Value: ?Sized>(&'arena Value);

impl<'arena, Value: ?Sized> Interned<'arena, Value> {
    /// Wraps a reference to an interned value.
    ///
    /// The value must be unique: no other `Interned` may point to an equal value at another
    /// address. Breaking this makes equal values compare unequal, and [`Ord`] crashes when it
    /// finds two equal values at different addresses, but memory stays safe, so the function is
    /// not `unsafe`.
    #[inline]
    #[must_use = "wrapping has no side effect"]
    pub const fn new_unchecked(value: &'arena Value) -> Self {
        Self(value)
    }

    /// Returns the inner reference with its full lifetime.
    #[inline]
    #[must_use = "reading the reference has no side effect"]
    pub const fn get(self) -> &'arena Value {
        self.0
    }
}

impl<Value: ?Sized> Clone for Interned<'_, Value> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<Value: ?Sized> Copy for Interned<'_, Value> {}

impl<Value: ?Sized> Deref for Interned<'_, Value> {
    type Target = Value;

    #[inline]
    fn deref(&self) -> &Value {
        self.0
    }
}

impl<Value: ?Sized> PartialEq for Interned<'_, Value> {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        ptr::eq(self.0, other.0)
    }
}

impl<Value: ?Sized> Eq for Interned<'_, Value> {}

impl<Value> PartialOrd for Interned<'_, Value>
where
    Value: ?Sized + PartialOrd,
{
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        if ptr::eq(self.0, other.0) {
            Some(Ordering::Equal)
        } else {
            let ordering = self.0.partial_cmp(other.0);
            assert_ne!(ordering, Some(Ordering::Equal), "an interned value is stored once");
            ordering
        }
    }
}

impl<Value> Ord for Interned<'_, Value>
where
    Value: ?Sized + Ord,
{
    fn cmp(&self, other: &Self) -> Ordering {
        if ptr::eq(self.0, other.0) {
            Ordering::Equal
        } else {
            let ordering = self.0.cmp(other.0);
            assert_ne!(ordering, Ordering::Equal, "an interned value is stored once");
            ordering
        }
    }
}

impl<Value: ?Sized> Hash for Interned<'_, Value> {
    #[inline]
    fn hash<State>(&self, state: &mut State)
    where
        State: Hasher,
    {
        ptr::hash(self.0, state);
    }
}

impl<Value> fmt::Debug for Interned<'_, Value>
where
    Value: ?Sized + fmt::Debug,
{
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

/// Interns slices of `Value` in an arena.
///
/// The lookup hashes the borrowed slice, so interning a list that already exists allocates
/// nothing; only a miss copies it into the arena. Combined with the stack buffer of
/// `collect_and_apply` ([`CollectAndApply`](crate::collect::CollectAndApply)), interning from
/// an iterator never touches the heap; such an iterator yields 8 items at most.
///
/// ```
/// use vulcan::{
///     arena::{Bump, BumpExtension as _},
///     intern::SliceInterner,
/// };
///
/// let arena = Bump::with_fixed_capacity(1024);
/// let mut lists = SliceInterner::with_capacity(&arena, 16);
/// let first = lists.intern(&[1_u32, 2, 3]);
/// let again = lists.intern_iter([1_u32, 2, 3].into_iter());
/// assert_eq!(first, again, "same list, same address");
/// assert!(lists.intern(&[]).is_empty());
/// ```
#[derive(Debug)]
pub struct SliceInterner<'arena, Value> {
    /// The arena that holds every interned list.
    arena: &'arena Bump,
    /// The interned non-empty lists.
    set: ProbeSet<&'arena [Value]>,
    /// The number of distinct non-empty lists the interner may hold.
    capacity: u32,
}

impl<'arena, Value> SliceInterner<'arena, Value>
where
    Value: Copy + Hash + Eq,
{
    /// Creates an empty interner that allocates in `arena` and allocates its table for
    /// `capacity` distinct non-empty lists.
    ///
    /// # Panics
    ///
    /// Panics if `capacity` is zero.
    #[must_use = "an interner that is never used wastes its allocation"]
    pub fn with_capacity(arena: &'arena Bump, capacity: u32) -> Self {
        assert!(capacity > 0, "an interner needs a capacity of at least one list");
        assert!(capacity <= 1 << 30_u32, "the slots of the table are counted in `u32`");
        let set = ProbeSet::with_capacity(capacity);
        assert!(set.len() == 0, "a new interner holds nothing");
        Self { arena, set, capacity }
    }

    /// Returns the unique copy of `items`, copying it into the arena on first sight.
    ///
    /// # Panics
    ///
    /// Panics if `items` is new and the interner already holds `capacity` lists.
    #[expect(
        clippy::inline_always,
        reason = "measured: out of line, a hit takes half as long again"
    )]
    #[inline(always)]
    #[track_caller]
    pub fn intern(&mut self, items: &[Value]) -> Interned<'arena, [Value]> {
        if items.is_empty() {
            // Every empty list is the same static slice: no allocation, and never stored.
            return Interned::new_unchecked(&[]);
        }
        assert!(self.set.len() <= self.capacity, "the interner stays within its capacity");
        let hash = probe_set_hash(items);
        match self.set.find(hash, |stored| *stored == items) {
            // The lookup has already compared the lists: comparing them again would double the
            // cost of a hit and check nothing new.
            Ok(existing) => Interned::new_unchecked(existing),
            Err(vacancy) => self.intern_missing(items, vacancy),
        }
    }

    /// Stores a list that the set does not hold yet, in the empty slot its lookup ended on.
    ///
    /// Apart from [`intern`](Self::intern), so that a hit, the common case, stays a short
    /// function that is inlined into the caller's loop.
    #[cold]
    #[inline(never)]
    #[track_caller]
    fn intern_missing(
        &mut self,
        items: &[Value],
        vacancy: ProbeSetVacancy,
    ) -> Interned<'arena, [Value]> {
        assert!(!items.is_empty(), "the empty list is never stored");
        assert!(self.len() < self.capacity, "the slice interner is full");
        // A fixed arena refuses what does not fit, so it cannot have grown here.
        let stored: &'arena [Value] = self.arena.allocate_exact(items.iter().copied());
        assert!(stored == items, "the arena copy equals the input");
        self.set.insert(vacancy, stored);
        assert!(!self.is_empty(), "the interner holds what it just stored");
        assert!(self.len() <= self.capacity, "the interner stays within its capacity");
        Interned::new_unchecked(stored)
    }

    /// Interns the items of an iterator, gathered on the stack.
    ///
    /// # Panics
    ///
    /// Panics if the iterator yields more items than `collect_and_apply` gathers
    /// ([`INLINE_ITEM_COUNT`]), or if the list is new and the
    /// interner already holds `capacity` lists.
    #[track_caller]
    pub fn intern_iter<Items>(&mut self, items: Items) -> Interned<'arena, [Value]>
    where
        Items: Iterator<Item = Value>,
    {
        items.collect_and_apply(|slice| self.intern_iter_collected(slice))
    }

    /// Interns the items that [`intern_iter`](Self::intern_iter) collected.
    ///
    /// Out of line: the collection calls it from four places, one per number of items it reads
    /// before it needs a buffer, and four inlined copies of the lookup made each of them slower
    /// (measured: 1.22 of 1.3.0 inlined, 0.84 out of line).
    #[inline(never)]
    #[track_caller]
    fn intern_iter_collected(&mut self, items: &[Value]) -> Interned<'arena, [Value]> {
        // No count of the lists before and after: `intern` checks the capacity, and reading
        // the count twice cost a lookup a tenth of its time.
        assert!(items.len() <= INLINE_ITEM_COUNT, "a collected list is short");
        self.intern(items)
    }

    /// Returns the number of distinct non-empty lists.
    ///
    /// # Panics
    ///
    /// Panics if the interner holds more lists than its capacity, a broken invariant.
    #[must_use = "reading the length has no side effect"]
    pub fn len(&self) -> u32 {
        let list_count = self.set.len();
        assert!(list_count <= self.capacity, "the interner stays within its capacity");
        list_count
    }

    /// Returns `true` if no non-empty list was interned.
    ///
    /// # Panics
    ///
    /// Panics if the length disagrees with the table, a broken invariant.
    #[must_use = "reading the length has no side effect"]
    pub fn is_empty(&self) -> bool {
        let empty = self.set.len() == 0;
        if empty {
            assert_eq!(self.len(), 0, "an empty interner holds no list");
        } else {
            assert!(self.len() > 0, "a non-empty interner holds a list");
        }
        empty
    }
}

/// A value stored with flags computed once, when it was interned.
///
/// Equality and hashing use `value` only, so a [`FlaggedInterner`] can be probed with a plain
/// `&Value`.
#[derive(Debug, Clone, Copy)]
pub struct WithFlags<Value, Flags> {
    /// The interned value.
    pub value: Value,
    /// Properties of `value`, computed at insertion.
    pub flags: Flags,
}

impl<Value, Flags> PartialEq for WithFlags<Value, Flags>
where
    Value: PartialEq,
{
    fn eq(&self, other: &Self) -> bool {
        self.value == other.value
    }
}

impl<Value, Flags> Eq for WithFlags<Value, Flags> where Value: Eq {}

impl<Value, Flags> Hash for WithFlags<Value, Flags>
where
    Value: Hash,
{
    fn hash<State>(&self, state: &mut State)
    where
        State: Hasher,
    {
        self.value.hash(state);
    }
}

// Lets the interner's set of `&WithFlags` be searched with a `&Value`, without building a key.
impl<Value, Flags> Borrow<Value> for &WithFlags<Value, Flags> {
    fn borrow(&self) -> &Value {
        &self.value
    }
}

/// Interns values in an arena together with flags derived from them.
///
/// The flags are computed once per distinct value, typically by OR-ing the flags of its children,
/// so later queries ("does this type reference an error?") are a single bit test.
///
/// ```
/// use vulcan::{
///     arena::{Bump, BumpExtension as _},
///     intern::FlaggedInterner,
/// };
///
/// const HAS_ERROR: u8 = 1;
///
/// let arena = Bump::with_fixed_capacity(1024);
/// let mut types = FlaggedInterner::with_capacity(&arena, 16);
/// let valid = types.intern("uint256", |_| 0);
/// let invalid = types.intern("<error>", |name| if name.starts_with('<') { HAS_ERROR } else { 0 });
/// assert_eq!(valid.flags & HAS_ERROR, 0);
/// assert_ne!(invalid.flags & HAS_ERROR, 0);
/// assert_eq!(types.intern("uint256", |_| unreachable!("computed once")), valid);
/// ```
#[derive(Debug)]
pub struct FlaggedInterner<'arena, Value, Flags> {
    /// The arena that holds every interned value.
    arena: &'arena Bump,
    /// The interned values with their flags.
    set: ProbeSet<&'arena WithFlags<Value, Flags>>,
    /// The number of distinct values the interner may hold.
    capacity: u32,
}

impl<'arena, Value, Flags> FlaggedInterner<'arena, Value, Flags>
where
    Value: Hash + Eq,
{
    /// Creates an empty interner that allocates in `arena` and allocates its table for
    /// `capacity` distinct values.
    ///
    /// # Panics
    ///
    /// Panics if `capacity` is zero.
    #[must_use = "an interner that is never used wastes its allocation"]
    pub fn with_capacity(arena: &'arena Bump, capacity: u32) -> Self {
        assert!(capacity > 0, "an interner needs a capacity of at least one value");
        assert!(capacity <= 1 << 30_u32, "the slots of the table are counted in `u32`");
        let set = ProbeSet::with_capacity(capacity);
        assert!(set.len() == 0, "a new interner holds nothing");
        Self { arena, set, capacity }
    }

    /// Returns the unique copy of `value`, computing its flags with `compute_flags` on first
    /// sight.
    ///
    /// # Panics
    ///
    /// Panics if `value` is new and the interner already holds `capacity` values.
    #[inline]
    #[track_caller]
    pub fn intern<Compute>(
        &mut self,
        value: Value,
        compute_flags: Compute,
    ) -> Interned<'arena, WithFlags<Value, Flags>>
    where
        Compute: FnOnce(&Value) -> Flags,
    {
        const {
            assert!(
                !mem::needs_drop::<WithFlags<Value, Flags>>(),
                "arena values must not need `Drop`"
            );
        };
        let hash = probe_set_hash(&value);
        match self.set.find(hash, |stored| stored.value == value) {
            // The lookup has already compared the values: comparing them again would check
            // nothing.
            Ok(existing) => Interned::new_unchecked(existing),
            Err(vacancy) => {
                let flags = compute_flags(&value);
                self.intern_missing(WithFlags { value, flags }, vacancy)
            }
        }
    }

    /// Stores a value that the set does not hold yet, in the empty slot its lookup ended on.
    ///
    /// Apart from [`intern`](Self::intern), so that a hit, the common case, stays a short
    /// function that is inlined into the caller's loop.
    #[cold]
    #[inline(never)]
    #[track_caller]
    fn intern_missing(
        &mut self,
        value: WithFlags<Value, Flags>,
        vacancy: ProbeSetVacancy,
    ) -> Interned<'arena, WithFlags<Value, Flags>> {
        assert!(self.len() < self.capacity, "the flagged interner is full");
        // A fixed arena refuses what does not fit, so it cannot have grown here.
        let stored: &'arena WithFlags<Value, Flags> = &self.arena.allocate_one(value)[0];
        self.set.insert(vacancy, stored);
        assert!(!self.is_empty(), "the interner holds what it just stored");
        assert!(self.len() <= self.capacity, "the interner stays within its capacity");
        Interned::new_unchecked(stored)
    }

    /// Returns the number of distinct values.
    ///
    /// # Panics
    ///
    /// Panics if the interner holds more values than its capacity, a broken invariant.
    #[must_use = "reading the length has no side effect"]
    pub fn len(&self) -> u32 {
        let value_count = self.set.len();
        assert!(value_count <= self.capacity, "the interner stays within its capacity");
        value_count
    }

    /// Returns `true` if nothing was interned.
    ///
    /// # Panics
    ///
    /// Panics if the length disagrees with the table, a broken invariant.
    #[must_use = "reading the length has no side effect"]
    pub fn is_empty(&self) -> bool {
        let empty = self.set.len() == 0;
        if empty {
            assert_eq!(self.len(), 0, "an empty interner holds no value");
        } else {
            assert!(self.len() > 0, "a non-empty interner holds a value");
        }
        empty
    }
}

/// Declares well-known symbols as `const`s, in a module.
///
/// Each name becomes a `const` [`Symbol`] numbered in declaration order, and the module exposes
/// `ALL` (the strings, to pre-fill an [`Interner`] with [`interner`]) and `LEN`. Because the
/// numbering is contiguous, "is this one of our keywords" is `symbol.as_u32() < LEN`, and a
/// sub-range is two comparisons. Duplicate strings fail compilation.
///
/// ```
/// use vulcan::arena::{Bump, BumpExtension as _};
///
/// vulcan::symbols! {
///     /// Language keywords.
///     pub mod keyword {
///         CONTRACT = "contract",
///         FUNCTION = "function",
///         RETURN = "return",
///     }
/// }
///
/// let arena = Bump::with_fixed_capacity(1024);
/// let mut interner = keyword::interner(&arena, 16);
/// assert_eq!(interner.intern("function"), keyword::FUNCTION);
/// assert!(keyword::contains(interner.intern("return")));
/// assert!(!keyword::contains(interner.intern("owner")));
/// ```
///
/// [`interner`]: Interner::prefilled
#[macro_export]
macro_rules! symbols {
    ($(#[$attr:meta])* $vis:vis mod $module:ident { $($name:ident = $text:literal),* $(,)? }) => {
        $(#[$attr])*
        // The items are `pub` so the module's own visibility decides who sees them.
        #[allow(unreachable_pub, reason = "visibility is controlled by the module")]
        $vis mod $module {
            /// The position of each symbol, in declaration order.
            #[allow(
                non_camel_case_types,
                clippy::upper_case_acronyms,
                reason = "variants mirror the const names"
            )]
            #[repr(u32)]
            enum Position { $($name),* }

            $(
                #[doc = concat!("The pre-interned symbol for `", $text, "`.")]
                #[allow(
                    clippy::as_conversions,
                    reason = "a fieldless `repr(u32)` enum converts to `u32` losslessly"
                )]
                pub const $name: $crate::intern::Symbol =
                    $crate::intern::Symbol::from_u32(Position::$name as u32);
            )*

            /// Every symbol string, in declaration order.
            pub const ALL: &[&str] = &[$($text),*];

            /// Number of symbols declared in this module.
            pub const LEN: u32 = $crate::convert::u32_from_usize(ALL.len());

            // A duplicate string makes its second arm unreachable, which fails compilation.
            #[deny(unreachable_patterns)]
            const _: fn(&str) = |text| match text { $($text => (),)* _ => () };
            const _: () = assert!(
                LEN <= $crate::intern::Symbol::INDEX_MAX,
                "too many symbols for a `u32` index"
            );

            /// Returns an interner for `capacity` strings that stores them in `arena`, pre-filled
            /// so that every `const` above resolves to its string.
            ///
            /// # Panics
            ///
            /// Panics if `capacity` is below `LEN`.
            #[must_use = "an interner that is never used wastes its allocation"]
            pub fn interner(
                arena: &$crate::arena::Bump,
                capacity: u32,
            ) -> $crate::intern::Interner<'_> {
                assert!(capacity >= LEN, "the interner holds every well-known symbol");
                let interner = $crate::intern::Interner::prefilled(arena, capacity, ALL);
                assert_eq!(interner.len(), LEN, "every well-known symbol is interned once");
                interner
            }

            /// Returns `true` if `symbol` is one of the symbols of this module.
            #[must_use = "a test has no side effect"]
            pub const fn contains(symbol: $crate::intern::Symbol) -> bool {
                let contained = symbol.as_u32() < LEN;
                if contained {
                    assert!(LEN > 0, "only a non-empty module contains a symbol");
                }
                contained
            }
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pre-fills an interner, then interns new and known strings: known strings keep their
    /// symbol, and the last symbol resolves to its string.
    #[test]
    fn interner_deduplicates_and_resolves() {
        let arena = Bump::with_fixed_capacity(1024);
        let mut interner = Interner::prefilled(&arena, 4, &["contract", "function"]);
        assert_eq!(interner.get("contract").map(Symbol::as_u32), Some(0));
        assert_eq!(interner.get("function").map(Symbol::as_u32), Some(1));
        let owner = interner.intern("owner");
        assert_eq!(interner.intern("owner"), owner);
        assert_eq!(interner.resolve(owner), "owner");
        assert_eq!(interner.len(), 3);
        assert!(interner.get("missing").is_none());
        assert_eq!(interner.intern(""), Symbol::from_u32(3), "the empty string is a string");
        assert_eq!(interner.resolve(Symbol::from_u32(3)), "");
    }

    /// Fills an interner to its capacity: known strings still intern once it is full.
    #[test]
    fn interner_fills_up_to_its_capacity() {
        let arena = Bump::with_fixed_capacity(64);
        let mut interner = Interner::with_capacity(&arena, 2);
        assert!(interner.is_empty());
        let first = interner.intern("a");
        let second = interner.intern("b");
        assert_eq!(interner.len(), interner.capacity(), "the interner is full");
        assert_eq!(interner.intern("a"), first, "a known string interns when full");
        assert_eq!(interner.intern("b"), second);
    }

    /// Interns one new string past the capacity, which must crash instead of growing the table.
    #[test]
    #[should_panic(expected = "the interner is full")]
    fn interner_refuses_the_string_past_its_capacity() {
        let arena = Bump::with_fixed_capacity(64);
        let mut interner = Interner::with_capacity(&arena, 2);
        let _first = interner.intern("a");
        let _second = interner.intern("b");
        let _third = interner.intern("c");
    }

    /// Resolves the first symbol past the last string, which belongs to no string here.
    #[test]
    #[should_panic(expected = "the symbol comes from this interner")]
    fn interner_refuses_a_foreign_symbol() {
        let arena = Bump::with_fixed_capacity(64);
        let mut interner = Interner::with_capacity(&arena, 2);
        let _first = interner.intern("a");
        let _string = interner.resolve(Symbol::from_u32(1));
    }

    /// Interns a string larger than the arena, which must crash instead of growing the arena.
    #[test]
    #[should_panic(expected = "the arena has room for it")]
    fn interner_refuses_a_string_past_the_arena() {
        let arena = Bump::with_fixed_capacity(8);
        let mut interner = Interner::with_capacity(&arena, 2);
        let long = "x".repeat(arena.chunk_capacity() + 1);
        let _symbol = interner.intern(&long);
    }

    /// Interns strings of every length from 0 to 40 bytes, and for each one a twin that differs
    /// in a single byte, at every position: every string gets its own symbol and resolves to
    /// itself, whichever branch builds its key (0 to 3 bytes, 4 to 7, 8 to 16, longer).
    #[test]
    fn interner_tells_strings_apart_at_every_length() {
        let arena = Bump::with_fixed_capacity(64 * 1024);
        let mut interner = Interner::with_capacity(&arena, 1024);
        let mut expected_count = 0_u32;
        for length in 0..=40_usize {
            let base: String = ('a'..='z').chain('A'..='Z').take(length).collect();
            let symbol = interner.intern(&base);
            expected_count += 1;
            assert_eq!(interner.resolve(symbol), base, "a string of {length} bytes resolves");
            for position in 0..length {
                let mut twin = base.clone();
                twin.replace_range(position..=position, "#");
                assert!(interner.get(&twin).is_none(), "the twin at {position} is new");
                let twin_symbol = interner.intern(&twin);
                expected_count += 1;
                assert_ne!(twin_symbol, symbol, "a twin of {length} bytes has its own symbol");
                assert_eq!(interner.resolve(twin_symbol), twin, "the twin resolves to itself");
            }
            assert_eq!(interner.intern(&base), symbol, "the string keeps its symbol");
        }
        assert_eq!(interner.len(), expected_count, "one symbol per distinct string");
    }

    /// Fills an interner to its capacity, the fullest its table gets, where probes are longest
    /// and wrap around the end of the table: every string is still found, with its symbol, and
    /// a string that was never interned is not.
    #[test]
    fn interner_finds_every_string_when_full() {
        let arena = Bump::with_fixed_capacity(64 * 1024);
        for capacity in [1_u32, 2, 3, 127, 128, 129, 1000] {
            let mut interner = Interner::with_capacity(&arena, capacity);
            for index in 0..capacity {
                let symbol = interner.intern(&format!("name_{index}"));
                assert_eq!(symbol.as_u32(), index, "symbols count up from zero");
            }
            assert_eq!(interner.len(), capacity, "the interner is full");
            for index in 0..capacity {
                let found = interner.get(&format!("name_{index}"));
                assert_eq!(found.map(Symbol::as_u32), Some(index), "a full table finds it");
            }
            assert!(interner.get("name_").is_none(), "a prefix of the names is not interned");
            assert!(interner.get(&format!("name_{capacity}")).is_none(), "one past the last");
        }
    }

    /// Interns long strings that share their first 8 bytes, their last 8 bytes and their length,
    /// and differ only in the middle, which the key covers by a digest: each gets its own symbol.
    #[test]
    fn interner_tells_long_strings_apart_by_their_middle() {
        let arena = Bump::with_fixed_capacity(4096);
        let mut interner = Interner::with_capacity(&arena, 32);
        let first = interner.intern("/usr/include/first/vulcan/layout.h");
        let second = interner.intern("/usr/include/other/vulcan/layout.h");
        assert_ne!(first, second, "the middles differ");
        assert_eq!(interner.intern("/usr/include/first/vulcan/layout.h"), first, "a long hit");
        assert_eq!(interner.get("/usr/include/other/vulcan/layout.h"), Some(second), "a long get");
        assert!(interner.get("/usr/include/third/vulcan/layout.h").is_none(), "a long miss");
        assert_eq!(interner.resolve(second), "/usr/include/other/vulcan/layout.h");
        assert_eq!(interner.len(), 2, "two distinct long strings");
    }

    /// Interns, for every length from 17 to 80 bytes, a string and each copy of it that differs
    /// in one byte: every position of every length reaches the key or the comparison, so each
    /// copy gets its own symbol, and interning it again finds that symbol.
    #[test]
    fn interner_tells_long_strings_apart_at_every_byte() {
        let arena = Bump::with_fixed_capacity(512 * 1024);
        let mut interner = Interner::with_capacity(&arena, 4096);
        let mut symbol_count = 0;
        for length in 17..=80_usize {
            let base = "a".repeat(length);
            let base_symbol = interner.intern(&base);
            symbol_count += 1;
            for position in 0..length {
                let changed =
                    format!("{}b{}", "a".repeat(position), "a".repeat(length - position - 1));
                let symbol = interner.intern(&changed);
                symbol_count += 1;
                assert_ne!(symbol, base_symbol, "byte {position} of {length} tells them apart");
                assert_eq!(interner.intern(&changed), symbol, "a long string is found again");
            }
        }
        assert_eq!(interner.len(), symbol_count, "one symbol per distinct string");
    }

    /// Pre-fills an interner with a repeated string, which would shift every later symbol.
    #[test]
    #[should_panic(expected = "duplicate prefilled string `contract`")]
    fn prefilled_rejects_duplicates() {
        let arena = Bump::with_fixed_capacity(64);
        let _interner = Interner::prefilled(&arena, 3, &["contract", "function", "contract"]);
    }

    /// A value whose equality must never be called.
    #[derive(Debug)]
    struct NoEq(u32);

    impl PartialEq for NoEq {
        fn eq(&self, _: &Self) -> bool {
            unreachable!("`Interned` must compare by address")
        }
    }

    /// Wraps equal values at two addresses: equality looks at the address only.
    #[test]
    fn interned_compares_by_address() {
        let (one, two) = (NoEq(1), NoEq(1));
        let first = Interned::new_unchecked(&one);
        let again = Interned::new_unchecked(&one);
        let other = Interned::new_unchecked(&two);
        assert_eq!(first, again);
        assert_ne!(first, other, "equal content at another address is a different value");
        assert_eq!(first.get().0, 1);
    }

    /// Orders two equal values at different addresses, which breaks uniqueness and must crash.
    #[test]
    #[should_panic(expected = "an interned value is stored once")]
    fn interned_ordering_rejects_duplicates() {
        let (one, two) = (1_u32, 1_u32);
        let _ordering = Interned::new_unchecked(&one).cmp(&Interned::new_unchecked(&two));
    }

    /// Interns a list twice, once from an iterator: the hit returns the same address without
    /// allocating, and the empty list is never stored.
    #[test]
    fn slice_interner_dedupes_without_reallocating() {
        let arena = Bump::with_fixed_capacity(1024);
        let mut lists = SliceInterner::with_capacity(&arena, 2);
        let first = lists.intern(&[1_u8, 2]);
        let room_bytes = arena.chunk_capacity();
        let again = lists.intern_iter([1_u8, 2].into_iter());
        assert_eq!(first, again);
        assert_eq!(arena.chunk_capacity(), room_bytes, "a hit must not allocate");
        assert_ne!(lists.intern(&[2_u8, 1]), first);
        assert_eq!(lists.len(), 2);
        assert!(lists.intern(&[]).is_empty());
        assert_eq!(lists.len(), 2, "the empty list is never stored, even when full");
    }

    /// Interns one new list past the capacity, which must crash.
    #[test]
    #[should_panic(expected = "the slice interner is full")]
    fn slice_interner_refuses_the_list_past_its_capacity() {
        let arena = Bump::with_fixed_capacity(64);
        let mut lists = SliceInterner::with_capacity(&arena, 1);
        let _first = lists.intern(&[1_u8]);
        let _second = lists.intern(&[2_u8]);
    }

    /// Interns one value three times: the flags are computed on the first call only.
    #[test]
    fn flags_are_computed_once() {
        let arena = Bump::with_fixed_capacity(64);
        let mut values = FlaggedInterner::with_capacity(&arena, 1);
        let mut calls = 0_u32;
        for _ in 0..3_u8 {
            let interned = values.intern(7_u32, |value| {
                calls += 1;
                value & 1
            });
            assert_eq!(interned.flags, 1);
        }
        assert_eq!(calls, 1);
        assert_eq!(values.len(), 1);
    }

    /// Interns one new value past the capacity, which must crash.
    #[test]
    #[should_panic(expected = "the flagged interner is full")]
    fn flagged_interner_refuses_the_value_past_its_capacity() {
        let arena = Bump::with_fixed_capacity(64);
        let mut values = FlaggedInterner::with_capacity(&arena, 1);
        let _first = values.intern(1_u32, |_| 0_u8);
        let _second = values.intern(2_u32, |_| 0_u8);
    }

    crate::symbols! {
        /// Test symbols.
        mod test_keyword {
            ALPHA = "alpha",
            BETA = "beta",
        }
    }

    /// Builds an interner from declared symbols: the constants are contiguous and resolve to
    /// their strings, and a new string is not one of them.
    #[test]
    fn symbols_are_contiguous_consts() {
        assert_eq!(test_keyword::ALPHA.as_u32(), 0);
        assert_eq!(test_keyword::BETA.as_u32(), 1);
        assert_eq!(test_keyword::LEN, 2);
        let arena = Bump::with_fixed_capacity(64);
        let mut interner = test_keyword::interner(&arena, 3);
        assert_eq!(interner.intern("beta"), test_keyword::BETA);
        assert!(!test_keyword::contains(interner.intern("gamma")));
    }

    /// Builds an interner from declared symbols with a capacity below their count.
    #[test]
    #[should_panic(expected = "the interner holds every well-known symbol")]
    fn symbols_refuse_a_capacity_below_their_count() {
        let arena = Bump::with_fixed_capacity(64);
        let _interner = test_keyword::interner(&arena, 1);
    }
}
