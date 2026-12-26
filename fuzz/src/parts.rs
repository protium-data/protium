//! A file that is taken apart. The schema and the metadata of a file are compressed, and their
//! lengths and checksums are in other places, so a fuzzer can hardly change them in the file.
//!
//! The parts are sections with a length (`u32`): the schema as JSON, the footer from the name
//! of the writer to the rows of the stripes, and the body. Then follows for every metadata
//! block its kind, its number of columns, and a section with its bytes.

/// The magic, the version, and no flags.
const HEADER: &[u8] = b"PROTIUM\x01\x00";

fn take<'a>(input: &mut &'a [u8]) -> &'a [u8] {
    let Some((length, rest)) = input.split_first_chunk() else {
        return std::mem::take(input);
    };
    let length = (u32::from_le_bytes(*length) as usize).min(rest.len());
    let (section, rest) = rest.split_at(length);
    *input = rest;
    section
}

fn varint(out: &mut Vec<u8>, mut value: usize) {
    while value >= 0x80 {
        out.push(value as u8 | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

/// The file with these parts.
pub fn join(mut input: &[u8]) -> Vec<u8> {
    let schema = zstd::bulk::compress(take(&mut input), 1).unwrap();
    let start_of_footer = take(&mut input);
    let body = take(&mut input);
    let mut blocks = Vec::new();
    while let Some((&[kind, columns], rest)) = input.split_first_chunk() {
        input = rest;
        blocks.push((kind, columns, take(&mut input)));
    }

    let mut file = HEADER.to_vec();
    file.extend((schema.len() as u32).to_le_bytes());
    file.extend(&schema);
    file.extend(body);
    let mut footer = crc32c::crc32c(&schema).to_le_bytes().to_vec();
    footer.extend(start_of_footer);
    varint(&mut footer, blocks.len());
    for (kind, columns, bytes) in blocks {
        file.extend(bytes);
        footer.push(kind);
        varint(&mut footer, usize::from(columns));
        // Equal lengths say that the block is not compressed.
        varint(&mut footer, bytes.len());
        varint(&mut footer, bytes.len());
        footer.extend(crc32c::crc32c(bytes).to_le_bytes());
    }
    file.extend(&footer);
    file.extend((footer.len() as u64).to_le_bytes());
    file.extend(crc32c::crc32c(&footer).to_le_bytes());
    file.extend(HEADER);
    file
}

/// Take a file apart that has its own schema. This is for good files only.
pub fn split(file: &[u8]) -> Vec<u8> {
    let read_varint = |at: &mut usize| {
        let (mut value, mut shift) = (0, 0);
        loop {
            let byte = file[*at];
            *at += 1;
            value |= usize::from(byte & 0x7f) << shift;
            shift += 7;
            if byte < 0x80 {
                return value;
            }
        }
    };
    assert_eq!(&file[..HEADER.len()], HEADER);
    let at = HEADER.len();
    let schema_length = u32::from_le_bytes(file[at..at + 4].try_into().unwrap()) as usize;
    let body = at + 4 + schema_length;
    let schema = zstd::decode_all(&file[at + 4..body]).unwrap();
    let trailer = file.len() - 21;
    let footer_length = u64::from_le_bytes(file[trailer..trailer + 8].try_into().unwrap());
    let footer = trailer - footer_length as usize;

    let mut at = footer + 4;
    at += read_varint(&mut at);
    read_varint(&mut at);
    for _ in 0..read_varint(&mut at) {
        read_varint(&mut at);
    }
    let start_of_footer = &file[footer + 4..at];
    let blocks: Vec<_> = (0..read_varint(&mut at))
        .map(|_| {
            let kind = file[at];
            at += 1;
            let columns = read_varint(&mut at) as u8;
            let lengths = (read_varint(&mut at), read_varint(&mut at));
            at += 4;
            (kind, columns, lengths)
        })
        .collect();
    let mut start = footer
        - blocks
            .iter()
            .map(|(_, _, (stored, _))| stored)
            .sum::<usize>();

    let mut out = Vec::new();
    let section = |out: &mut Vec<u8>, bytes: &[u8]| {
        out.extend((bytes.len() as u32).to_le_bytes());
        out.extend(bytes);
    };
    section(&mut out, &schema);
    section(&mut out, start_of_footer);
    section(&mut out, &file[body..start]);
    for (kind, columns, (stored, raw)) in blocks {
        let bytes = &file[start..start + stored];
        start += stored;
        out.extend([kind, columns]);
        if stored == raw {
            section(&mut out, bytes);
        } else {
            section(&mut out, &zstd::decode_all(bytes).unwrap());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn parts_of_a_file_make_the_same_file() {
        for name in ["types", "coders", "repeated", "empty"] {
            let path = format!("../tests/fixtures/archive/{name}.protium");
            let parts = super::split(&std::fs::read(path).unwrap());
            assert_eq!(super::split(&super::join(&parts)), parts, "{name}");
        }
    }
}
