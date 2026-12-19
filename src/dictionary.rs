const DICTIONARY: &[u8; 122_784] = include_bytes!("decode/dictionary.bin");

pub(crate) const MIN_WORD_LENGTH: usize = 4;
pub(crate) const MAX_WORD_LENGTH: usize = 24;

const SIZE_BITS_BY_LENGTH: [u8; 32] = [
    0, 0, 0, 0, 10, 10, 11, 11, 10, 10, 10, 10, 10, 9, 9, 8, 7, 7, 8, 7, 7, 6, 6, 5, 5, 0, 0, 0, 0,
    0, 0, 0,
];

const OFFSETS_BY_LENGTH: [usize; 32] = [
    0, 0, 0, 0, 0, 4096, 9216, 21504, 35840, 44032, 53248, 63488, 74752, 87040, 93696, 100864,
    104704, 106752, 108928, 113536, 115968, 118528, 119872, 121280, 122016, 122784, 122784, 122784,
    122784, 122784, 122784, 122784,
];

const PREFIX_SUFFIX: &[u8; 217] = b"\x01 \x02, \x08 of the \x04 of \x02s \x01.\x05 and \x04 in \x01\"\x04 to \x02\">\x01\n\x02. \x01]\x05 for \x03 a \x06 that \x01'\x06 with \x06 from \x04 by \x01(\x06. The \x04 on \x04 as \x04 is \x04ing \x02\n\t\x01:\x03ed \x02=\"\x04 at \x03ly \x01,\x02='\x05.com/\x07. This \x05 not \x03er \x03al \x04ful \x04ive \x05less \x04est \x04ize \x02\xc2\xa0\x04ous \x05 the \x02e \x00";

const PREFIX_SUFFIX_MAP: [u16; 50] = [
    0, 2, 5, 14, 19, 22, 24, 30, 35, 37, 42, 45, 47, 50, 52, 58, 62, 69, 71, 78, 85, 90, 92, 99,
    104, 109, 114, 119, 122, 124, 128, 131, 136, 140, 142, 145, 151, 159, 165, 169, 173, 178, 183,
    189, 194, 199, 202, 207, 213, 216,
];

const TRANSFORMS: [u8; 363] = [
    49, 0, 49, 49, 0, 0, 0, 0, 0, 49, 12, 49, 49, 10, 0, 49, 0, 47, 0, 0, 49, 4, 0, 0, 49, 0, 3,
    49, 10, 49, 49, 0, 6, 49, 13, 49, 49, 1, 49, 1, 0, 0, 49, 0, 1, 0, 10, 0, 49, 0, 7, 49, 0, 9,
    48, 0, 0, 49, 0, 8, 49, 0, 5, 49, 0, 10, 49, 0, 11, 49, 3, 49, 49, 0, 13, 49, 0, 14, 49, 14,
    49, 49, 2, 49, 49, 0, 15, 49, 0, 16, 0, 10, 49, 49, 0, 12, 5, 0, 49, 0, 0, 1, 49, 15, 49, 49,
    0, 18, 49, 0, 17, 49, 0, 19, 49, 0, 20, 49, 16, 49, 49, 17, 49, 47, 0, 49, 49, 4, 49, 49, 0,
    22, 49, 11, 49, 49, 0, 23, 49, 0, 24, 49, 0, 25, 49, 7, 49, 49, 1, 26, 49, 0, 27, 49, 0, 28, 0,
    0, 12, 49, 0, 29, 49, 20, 49, 49, 18, 49, 49, 6, 49, 49, 0, 21, 49, 10, 1, 49, 8, 49, 49, 0,
    31, 49, 0, 32, 47, 0, 3, 49, 5, 49, 49, 9, 49, 0, 10, 1, 49, 10, 8, 5, 0, 21, 49, 11, 0, 49,
    10, 10, 49, 0, 30, 0, 0, 5, 35, 0, 49, 47, 0, 2, 49, 10, 17, 49, 0, 36, 49, 0, 33, 5, 0, 0, 49,
    10, 21, 49, 10, 5, 49, 0, 37, 0, 0, 30, 49, 0, 38, 0, 11, 0, 49, 0, 39, 0, 11, 49, 49, 0, 34,
    49, 11, 8, 49, 10, 12, 0, 0, 21, 49, 0, 40, 0, 10, 12, 49, 0, 41, 49, 0, 42, 49, 11, 17, 49, 0,
    43, 0, 10, 5, 49, 11, 10, 0, 0, 34, 49, 10, 33, 49, 0, 44, 49, 11, 5, 45, 0, 49, 0, 0, 33, 49,
    10, 30, 49, 11, 30, 49, 0, 46, 49, 11, 1, 49, 10, 34, 0, 10, 33, 0, 11, 30, 0, 11, 1, 49, 11,
    33, 49, 11, 21, 49, 11, 12, 0, 11, 5, 49, 11, 34, 0, 11, 12, 0, 10, 30, 0, 11, 34, 0, 10, 34,
];

const TRANSFORM_COUNT: usize = TRANSFORMS.len() / 3;

#[derive(Clone, Copy)]
struct TransformInfo {
    prefix: [u8; 8],
    prefix_len: u8,
    suffix: [u8; 8],
    suffix_len: u8,
    kind: u8,
}

const TRANSFORM_INFO: [TransformInfo; TRANSFORM_COUNT] = {
    let mut infos = [TransformInfo {
        prefix: [0; 8],
        prefix_len: 0,
        suffix: [0; 8],
        suffix_len: 0,
        kind: 0,
    }; TRANSFORM_COUNT];
    let mut index = 0;
    while index < TRANSFORM_COUNT {
        let base = index * 3;
        let prefix_start = PREFIX_SUFFIX_MAP[TRANSFORMS[base] as usize] as usize;
        let prefix_len = PREFIX_SUFFIX[prefix_start] as usize;
        let suffix_start = PREFIX_SUFFIX_MAP[TRANSFORMS[base + 2] as usize] as usize;
        let suffix_len = PREFIX_SUFFIX[suffix_start] as usize;
        let mut prefix = [0_u8; 8];
        let mut suffix = [0_u8; 8];
        let mut i = 0;
        while i < prefix_len {
            prefix[i] = PREFIX_SUFFIX[prefix_start + 1 + i];
            i += 1;
        }
        let mut i = 0;
        while i < suffix_len {
            suffix[i] = PREFIX_SUFFIX[suffix_start + 1 + i];
            i += 1;
        }
        infos[index] = TransformInfo {
            prefix,
            prefix_len: prefix_len as u8,
            suffix,
            suffix_len: suffix_len as u8,
            kind: TRANSFORMS[base + 1],
        };
        index += 1;
    }
    infos
};

const IDENTITY: u8 = 0;
const UPPERCASE_FIRST: u8 = 10;
const UPPERCASE_ALL: u8 = 11;
const OMIT_FIRST_BASE: u8 = 11;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DictionaryError {
    CopyLength,
    Distance,
    Transform,
    Word,
}

pub(crate) const fn size_bits(word_length: usize) -> u8 {
    if word_length < SIZE_BITS_BY_LENGTH.len() {
        SIZE_BITS_BY_LENGTH[word_length]
    } else {
        0
    }
}

pub(crate) fn word(word_length: usize, word_index: usize) -> Option<&'static [u8]> {
    let bits = size_bits(word_length);
    if bits == 0 || word_index >= (1_usize << bits) {
        return None;
    }
    let offset =
        OFFSETS_BY_LENGTH[word_length].checked_add(word_index.checked_mul(word_length)?)?;
    DICTIONARY.get(offset..offset.checked_add(word_length)?)
}

// RFC 7932 §8: casing preserves byte length and the longest prefix/suffix
// pair adds 13 bytes. The decoder keeps one word across output calls.
pub(crate) const MAX_TRANSFORMED_LENGTH: usize = MAX_WORD_LENGTH + 13;

#[cfg(test)]
pub(crate) fn transform(
    distance: usize,
    copy_length: usize,
    max_backward_distance: usize,
) -> Result<Vec<u8>, DictionaryError> {
    let mut output = [0; MAX_TRANSFORMED_LENGTH];
    let len = transform_into(distance, copy_length, max_backward_distance, &mut output)?;
    Ok(output[..len].to_vec())
}

pub(crate) fn transform_into(
    distance: usize,
    copy_length: usize,
    max_backward_distance: usize,
    output: &mut [u8; MAX_TRANSFORMED_LENGTH],
) -> Result<usize, DictionaryError> {
    let shift = size_bits(copy_length);
    if shift == 0 {
        return Err(DictionaryError::CopyLength);
    }

    let address = distance
        .checked_sub(max_backward_distance)
        .and_then(|distance| distance.checked_sub(1))
        .ok_or(DictionaryError::Distance)?;
    let word_mask = (1_usize << shift) - 1;
    let word_index = address & word_mask;
    let transform_index = address >> shift;
    if transform_index >= TRANSFORM_COUNT {
        return Err(DictionaryError::Transform);
    }

    let word_offset = OFFSETS_BY_LENGTH[copy_length] + word_index * copy_length;
    let word = DICTIONARY
        .get(word_offset..word_offset + copy_length)
        .ok_or(DictionaryError::Word)?;

    let info = TRANSFORM_INFO
        .get(transform_index)
        .ok_or(DictionaryError::Transform)?;
    let prefix = &info.prefix[..usize::from(info.prefix_len)];
    let transform_type = info.kind;
    let suffix = &info.suffix[..usize::from(info.suffix_len)];

    let (start, end) = match transform_type {
        1..=9 => (0, word.len().saturating_sub(usize::from(transform_type))),
        12..=20 => {
            let omitted = usize::from(transform_type - OMIT_FIRST_BASE);
            (omitted.min(word.len()), word.len())
        }
        IDENTITY | UPPERCASE_FIRST | UPPERCASE_ALL => (0, word.len()),
        _ => return Err(DictionaryError::Transform),
    };

    let transformed_word = &word[start..end];
    let word_start = prefix.len();
    let word_end = word_start + transformed_word.len();
    let len = word_end + suffix.len();
    copy_short(&mut output[..word_start], prefix);
    copy_short(&mut output[word_start..word_end], transformed_word);
    copy_short(&mut output[word_end..len], suffix);

    match transform_type {
        UPPERCASE_FIRST if word_start != word_end => {
            uppercase_at(&mut output[word_start..word_end], 0);
        }
        UPPERCASE_ALL => {
            let mut offset = 0;
            while offset < word_end - word_start {
                offset += uppercase_at(&mut output[word_start..word_end], offset);
            }
        }
        _ => {}
    }

    Ok(len)
}

// Prefix, word, suffix and transformed output copies are at most 37 bytes.
// Fixed-width overlapping loads and stores copy exact spans without slice
// bounds checks or libc memmove calls.
#[inline(always)]
pub(crate) fn copy_short(dst: &mut [u8], src: &[u8]) {
    let len = src.len();
    debug_assert!(len <= 64 && dst.len() >= len);
    if len == 0 {
        return;
    }
    // SAFETY: `dst` and `src` both have at least `len` bytes and do not
    // overlap. Every access covers two bytes through 16-byte blocks whose
    // head/tail positions remain inside `0..len`.
    unsafe {
        let dst = dst.as_mut_ptr();
        let src = src.as_ptr();
        if len >= 16 {
            copy16(dst, src);
            copy16(dst.add(len - 16), src.add(len - 16));
            if len > 32 {
                copy16(dst.add(16), src.add(16));
                if len > 48 {
                    copy16(dst.add(32), src.add(32));
                }
            }
        } else if len >= 8 {
            copy8(dst, src);
            copy8(dst.add(len - 8), src.add(len - 8));
        } else if len >= 4 {
            copy4(dst, src);
            copy4(dst.add(len - 4), src.add(len - 4));
        } else if len >= 2 {
            copy2(dst, src);
            copy2(dst.add(len - 2), src.add(len - 2));
        } else {
            *dst = *src;
        }
    }
}

#[inline(always)]
unsafe fn copy16(dst: *mut u8, src: *const u8) {
    let value = unsafe { src.cast::<u128>().read_unaligned() };
    unsafe { dst.cast::<u128>().write_unaligned(value) };
}

#[inline(always)]
unsafe fn copy8(dst: *mut u8, src: *const u8) {
    let value = unsafe { src.cast::<u64>().read_unaligned() };
    unsafe { dst.cast::<u64>().write_unaligned(value) };
}

#[inline(always)]
unsafe fn copy4(dst: *mut u8, src: *const u8) {
    let value = unsafe { src.cast::<u32>().read_unaligned() };
    unsafe { dst.cast::<u32>().write_unaligned(value) };
}

#[inline(always)]
unsafe fn copy2(dst: *mut u8, src: *const u8) {
    let value = unsafe { src.cast::<u16>().read_unaligned() };
    unsafe { dst.cast::<u16>().write_unaligned(value) };
}

fn uppercase_at(word: &mut [u8], offset: usize) -> usize {
    let first = word[offset];
    if first < 0xc0 {
        if first.is_ascii_lowercase() {
            word[offset] ^= 32;
        }
        1
    } else if first < 0xe0 {
        if offset + 1 < word.len() {
            word[offset + 1] ^= 32;
            2
        } else {
            1
        }
    } else if offset + 2 < word.len() {
        word[offset + 2] ^= 5;
        3
    } else {
        word.len() - offset
    }
}

#[cfg(test)]
mod tests {
    use super::{DictionaryError, size_bits, transform, word};

    fn distance(word_index: usize, transform_index: usize, max_backward: usize) -> usize {
        max_backward + 1 + (transform_index << 10) + word_index
    }

    #[test]
    fn short_copy_matches_exact_copy_for_every_supported_length() {
        for len in 0..=64 {
            let src: Vec<u8> = (0..len).map(|index| (index * 37 + 11) as u8).collect();
            let mut dst = [0xa5_u8; 64];
            super::copy_short(&mut dst[..len], &src);
            assert_eq!(&dst[..len], src.as_slice());
            assert!(dst[len..].iter().all(|&byte| byte == 0xa5));
        }
    }

    #[test]
    fn every_transform_fits_the_decoder_buffer() {
        let mut largest = 0;
        for length in super::MIN_WORD_LENGTH..=super::MAX_WORD_LENGTH {
            for index in 0..super::TRANSFORM_COUNT {
                let distance = 1 + (index << size_bits(length));
                let bytes = transform(distance, length, 0).unwrap();
                largest = largest.max(bytes.len());
            }
        }
        assert_eq!(largest, super::MAX_TRANSFORMED_LENGTH);
    }

    #[test]
    fn exposes_dictionary_words_by_length_and_index() {
        assert_eq!(size_bits(4), 10);
        assert_eq!(word(4, 0), Some(b"time".as_slice()));
        assert_eq!(word(3, 0), None);
    }

    #[test]
    fn decodes_first_length_four_word() {
        assert_eq!(transform(1, 4, 0).unwrap(), b"time");
    }

    #[test]
    fn applies_prefix_suffix_and_case_transforms() {
        assert_eq!(transform(distance(0, 1, 0), 4, 0).unwrap(), b"time ");
        assert_eq!(transform(distance(0, 2, 0), 4, 0).unwrap(), b" time ");
        assert_eq!(transform(distance(0, 4, 0), 4, 0).unwrap(), b"Time ");
        assert_eq!(transform(distance(0, 44, 0), 4, 0).unwrap(), b"TIME");
    }

    #[test]
    fn applies_omit_transforms() {
        assert_eq!(transform(distance(0, 3, 0), 4, 0).unwrap(), b"ime");
        assert_eq!(transform(distance(0, 12, 0), 4, 0).unwrap(), b"tim");
    }

    #[test]
    fn address_is_relative_to_current_backward_distance() {
        assert_eq!(transform(1009, 4, 1008).unwrap(), b"time");
    }

    #[test]
    fn rejects_invalid_dictionary_addresses() {
        assert_eq!(transform(1, 3, 0), Err(DictionaryError::CopyLength));
        assert_eq!(transform(4, 4, 4), Err(DictionaryError::Distance));
        assert_eq!(
            transform(distance(0, 121, 0), 4, 0),
            Err(DictionaryError::Transform)
        );
    }
}
