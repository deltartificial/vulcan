//! Fuzz target: an `Interner` against a list of strings and a map of their positions.

#![no_main]

extern crate alloc;

use alloc::collections::BTreeMap;
use core::iter;
use libfuzzer_sys::fuzz_target;
use vulcan::{
    arena::{Bump, BumpExtension as _},
    convert::{u32_from_usize, usize_from_u32},
    division::Divide as _,
    intern::{Interner, Symbol},
};

/// The longest word an operation interns, in bytes: 20 bytes of padding and four letters.
const WORD_SIZE_BYTES_MAX: u32 = 24;

// Drives the interner and a model (a `Vec<String>` of the strings in insertion order, and a map
// from string to position) with the same operations. The first byte picks the capacity; each
// following pair of bytes is an operation, whose high bits pick the length of the padding of the
// word, and its argument. Interning the same string twice
// gives the same symbol, resolving a symbol gives its string back, and a new string is interned
// only while the model holds fewer strings than the capacity.
fuzz_target!(|data: &[u8]| {
    let Some((&capacity_byte, operations)) = data.split_first() else { return };
    let capacity = u32::from(capacity_byte.remainder(16)) + 1;
    let arena = Bump::with_fixed_capacity(capacity * WORD_SIZE_BYTES_MAX);
    let mut interner = Interner::with_capacity(&arena, capacity);
    let mut strings: Vec<String> = Vec::new();
    let mut positions: BTreeMap<String, u32> = BTreeMap::new();

    for &[operation, argument] in operations.as_chunks::<2>().0 {
        // Words from a three-letter alphabet, up to four letters long, so they repeat often,
        // after 0 to 20 bytes of padding, so they cover every way the interner keys a string:
        // up to 3 bytes, up to 7, up to 16, and longer.
        let padding_size_bytes = u32::from((operation >> 2_u8).remainder(6)) * 4;
        let letter_count = u32::from(argument.remainder(5));
        let letters =
            (0..letter_count).map(|shift| char::from(b'a' + (argument >> shift).remainder(3)));
        let word: String =
            iter::repeat_n('_', usize_from_u32(padding_size_bytes)).chain(letters).collect();
        assert!(word.len() <= usize_from_u32(WORD_SIZE_BYTES_MAX), "a word fits in its budget");
        match operation.remainder(3) {
            0 => {
                let known = positions.get(&word).copied();
                let has_room = strings.len() < usize_from_u32(capacity);
                if let Some(position) = known {
                    assert_eq!(interner.intern(&word), Symbol::from_u32(position), "same symbol");
                } else {
                    if has_room {
                        let symbol = interner.intern(&word);
                        assert_eq!(usize_from_u32(symbol.as_u32()), strings.len(), "a new symbol");
                        let _previous = positions.insert(word.clone(), symbol.as_u32());
                        strings.push(word);
                    } else {
                        // A new string past the capacity crashes; check it was never stored.
                        assert!(interner.get(&word).is_none(), "a full interner has no new string");
                    }
                }
            }
            1 => {
                let expected = positions.get(&word).map(|&position| Symbol::from_u32(position));
                assert_eq!(interner.get(&word), expected, "a lookup matches the model");
            }
            _ => {
                if let Some(count) = u32::try_from(strings.len()).ok().filter(|&count| count > 0) {
                    let position = u32::from(argument).remainder(count);
                    let resolved = interner.resolve(Symbol::from_u32(position));
                    assert_eq!(resolved, strings[usize_from_u32(position)], "resolve round-trips");
                }
            }
        }
        assert_eq!(interner.len(), u32_from_usize(strings.len()), "the counts match");
        assert!(interner.len() <= capacity, "the capacity is respected");
    }
});
