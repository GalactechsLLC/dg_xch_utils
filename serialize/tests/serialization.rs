use dg_xch_serialize::{
    ChiaProtocolVersion, ChiaSerialize, MAX_DECODE_SIZE, decode_size, encode_size,
    parse_vec_limited,
};
use std::collections::HashMap;
use std::fmt::Debug;
use std::io::{Cursor, ErrorKind, Read};

const VERSIONS: [ChiaProtocolVersion; 4] = [
    ChiaProtocolVersion::Chia0_0_34,
    ChiaProtocolVersion::Chia0_0_35,
    ChiaProtocolVersion::Chia0_0_36,
    ChiaProtocolVersion::Chia0_0_37,
];

fn assert_wire<T: ChiaSerialize + Debug + PartialEq>(value: T, expected: &[u8]) {
    for version in VERSIONS {
        assert_eq!(value.to_bytes(version).unwrap(), expected);
        let mut appended = vec![0xaa, 0xbb];
        value.append_bytes(&mut appended, version).unwrap();
        assert_eq!(&appended[2..], expected);
        assert_eq!(&appended[..2], &[0xaa, 0xbb]);
        assert_eq!(T::from_bytes_exact(expected, version).unwrap(), value);
    }
}

#[test]
fn composite_wire_golden_values() {
    assert_wire(String::new(), &[0, 0, 0, 0]);
    assert_wire("a\0é".to_owned(), &[0, 0, 0, 4, b'a', 0, 0xc3, 0xa9]);
    assert_wire(None::<u64>, &[0]);
    assert_wire(Some(0x1234u16), &[1, 0x12, 0x34]);
    assert_wire((0x1234u16, -2i16), &[0x12, 0x34, 0xff, 0xfe]);
    assert_wire(
        (true, vec![1u16, 0xfffe], Some("é".to_owned())),
        &[1, 0, 0, 0, 2, 0, 1, 0xff, 0xfe, 1, 0, 0, 0, 2, 0xc3, 0xa9],
    );
    assert_wire(Vec::<u16>::new(), &[0, 0, 0, 0]);
    assert_wire(
        vec![vec![Some(1u8), None], vec![]],
        &[0, 0, 0, 2, 0, 0, 0, 2, 1, 1, 0, 0, 0, 0, 0],
    );
    assert_wire(HashMap::<u8, u8>::new(), &[0, 0, 0, 0]);
    assert_wire(
        HashMap::from([(0x1234u16, Some("a".to_owned()))]),
        &[0, 0, 0, 1, 0x12, 0x34, 1, 0, 0, 0, 1, b'a'],
    );
}

#[test]
fn large_vectors_strings_and_map_iteration_roundtrip() {
    for version in VERSIONS {
        let value: Vec<_> = (0..4096u32).map(|n| (n, Some(n as u16))).collect();
        let mut expected = 4096u32.to_be_bytes().to_vec();
        for (number, short) in &value {
            expected.extend_from_slice(&number.to_be_bytes());
            expected.push(1);
            expected.extend_from_slice(&short.unwrap().to_be_bytes());
        }
        assert_eq!(value.to_bytes(version).unwrap(), expected);
        assert_eq!(
            Vec::<(u32, Option<u16>)>::from_bytes_exact(&expected, version).unwrap(),
            value
        );

        let value = "é\0abc".repeat(1024);
        let mut expected = (value.len() as u32).to_be_bytes().to_vec();
        expected.extend_from_slice(value.as_bytes());
        assert_eq!(value.to_bytes(version).unwrap(), expected);
        assert_eq!(String::from_bytes_exact(&expected, version).unwrap(), value);

        let map: HashMap<_, _> = (0..64u16).map(|n| (n, vec![n, n + 1])).collect();
        let mut expected = 64u32.to_be_bytes().to_vec();
        for (key, value) in &map {
            expected.extend_from_slice(&key.to_be_bytes());
            expected.extend_from_slice(&2u32.to_be_bytes());
            for item in value {
                expected.extend_from_slice(&item.to_be_bytes());
            }
        }
        assert_eq!(map.to_bytes(version).unwrap(), expected);
        assert_eq!(
            HashMap::<u16, Vec<u16>>::from_bytes_exact(&expected, version).unwrap(),
            map
        );
    }
}

#[test]
fn string_error_and_cursor_behavior() {
    for (wire, kind, position) in [
        (&[0, 0, 0][..], ErrorKind::UnexpectedEof, 3),
        (&[0xff, 0xff, 0xff, 0xff][..], ErrorKind::InvalidInput, 4),
        (&[0, 0, 0, 2, b'a'][..], ErrorKind::InvalidInput, 4),
        (&[0, 0, 0, 2, 0xff, 0xff, 9][..], ErrorKind::InvalidInput, 6),
    ] {
        let mut cursor = Cursor::new(wire);
        let error = String::from_bytes(&mut cursor, VERSIONS[0]).unwrap_err();
        assert_eq!(error.kind(), kind);
        assert_eq!(cursor.position(), position);
    }
    let mut cursor = Cursor::new(&[9, 0, 0, 0, 1, b'a', 8][..]);
    cursor.set_position(1);
    assert_eq!(String::from_bytes(&mut cursor, VERSIONS[0]).unwrap(), "a");
    assert_eq!(cursor.position(), 6);
    assert_eq!(u8::from_bytes(&mut cursor, VERSIONS[0]).unwrap(), 8);
    assert!(String::from_bytes_exact(&[0, 0, 0, 0, 9], VERSIONS[0]).is_err());
}

#[test]
fn collection_decode_limits_and_truncation_are_unchanged() {
    let max_count = u32::MAX.to_be_bytes();
    assert!(Vec::<u8>::from_bytes_exact(&max_count, VERSIONS[0]).is_err());
    assert!(HashMap::<u8, u8>::from_bytes_exact(&max_count, VERSIONS[0]).is_err());

    let wire = [0, 0, 0, 3, 10, 20, 30, 40];
    let mut cursor = Cursor::new(wire.as_slice());
    assert_eq!(
        parse_vec_limited::<u8>(&mut cursor, VERSIONS[0], 2, Some(1)).unwrap(),
        vec![10, 20]
    );
    assert_eq!(cursor.position(), 7);
    assert_eq!(u8::from_bytes(&mut cursor, VERSIONS[0]).unwrap(), 40);

    let mut cursor = Cursor::new(max_count.as_slice());
    assert!(
        parse_vec_limited::<u8>(&mut cursor, VERSIONS[0], 0, Some(1))
            .unwrap()
            .is_empty()
    );
    assert_eq!(cursor.position(), 4);
}

#[test]
fn atom_size_golden_boundaries() {
    for (size, expected) in [
        (0, vec![0x80]),
        (0x3f, vec![0xbf]),
        (0x40, vec![0xc0, 0x40]),
        (0x1fff, vec![0xdf, 0xff]),
        (0x2000, vec![0xe0, 0x20, 0]),
        (0xfffff, vec![0xef, 0xff, 0xff]),
        (0x100000, vec![0xf0, 0x10, 0, 0]),
        (0x7ffffff, vec![0xf7, 0xff, 0xff, 0xff]),
        (0x8000000, vec![0xf8, 8, 0, 0, 0]),
        (MAX_DECODE_SIZE - 1, vec![0xfb, 0xff, 0xff, 0xff, 0xff]),
    ] {
        let mut encoded = Vec::new();
        encode_size(&mut encoded, size).unwrap();
        assert_eq!(encoded, expected);
        let mut cursor = Cursor::new(&encoded[1..]);
        assert_eq!(decode_size(&mut cursor, encoded[0]).unwrap(), size);
        assert_eq!(cursor.position() as usize, encoded.len() - 1);
    }
    assert_eq!(
        encode_size(&mut Vec::new(), MAX_DECODE_SIZE)
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidData
    );
}

// Reference decoder keeps the original allocation and read/error ordering.
fn reference_decode_size(stream: &mut dyn Read, initial: u8) -> std::io::Result<u64> {
    let invalid = || std::io::Error::new(ErrorKind::InvalidInput, "bad encoding");
    if initial & 0x80 == 0 {
        return Err(invalid());
    }
    let mut count = 0;
    let mut mask = 0x80;
    let mut first = initial;
    while first & mask != 0 {
        count += 1;
        first &= 0xff ^ mask;
        mask >>= 1;
    }
    let mut blob = vec![0; count];
    blob[0] = first;
    if count > 1 {
        stream.read_exact(&mut blob[1..])?;
    }
    if blob.len() > 6 {
        return Err(invalid());
    }
    let value = blob
        .into_iter()
        .fold(0u64, |value, byte| (value << 8) + u64::from(byte));
    if value >= MAX_DECODE_SIZE {
        return Err(invalid());
    }
    Ok(value)
}

#[test]
fn atom_size_all_prefixes_preserve_acceptance_errors_and_consumption() {
    for initial in 0..=u8::MAX {
        for len in 0..=8 {
            for payload in [[0; 8], [0xff; 8], [0, 1, 2, 3, 4, 5, 6, 7]] {
                let mut actual_cursor = Cursor::new(&payload[..len]);
                let mut reference_cursor = actual_cursor.clone();
                let actual = decode_size(&mut actual_cursor, initial)
                    .map_err(|error| (error.kind(), error.to_string()));
                let expected = reference_decode_size(&mut reference_cursor, initial)
                    .map_err(|error| (error.kind(), error.to_string()));
                assert_eq!(actual, expected, "prefix={initial:#x}, len={len}");
                assert_eq!(actual_cursor.position(), reference_cursor.position());
            }
        }
    }
}
