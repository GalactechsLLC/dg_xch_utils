// The read loop disconnects peers on unknown message types. Check all 256 codes
// against Chia 3.0.0-b2 and the local genesis-work extension.

use dg_xch_core::protocols::ProtocolMessageTypes;
use dg_xch_core::protocols::shared::ErrorMessage;
use dg_xch_serialize::{ChiaProtocolVersion, ChiaSerialize};
use std::io::Cursor;

#[test]
fn recognized_codes_match_chia_and_the_genesis_extension() {
    for code in 0..=u8::MAX {
        let message = ProtocolMessageTypes::from(code);
        match code {
            // 4 was replaced by 66. The intermediate 0.0.38 plot IDs 112 and 113 were retired.
            1 | 3 | 5..=111 | 114 | 115 | 255 => assert_eq!(message as u8, code),
            240 => assert_eq!(message, ProtocolMessageTypes::NewGenesisTimelord),
            _ => assert_eq!(
                message,
                ProtocolMessageTypes::Unknown,
                "unexpected code {code}"
            ),
        }
    }
}

// The `error` message body is int16 code, str message, Optional[bytes] data. It must decode
// from that exact wire shape and round-trip byte-identically.
#[test]
fn error_message_wire_shape_matches_chia() {
    let v = ChiaProtocolVersion::default();
    // Hand-built wire encoding: int16 BE -13, "no fee" (u32 len + utf8), None tag.
    let mut chia_bytes: Vec<u8> = Vec::new();
    chia_bytes.extend((-13i16).to_be_bytes());
    chia_bytes.extend(6u32.to_be_bytes());
    chia_bytes.extend(b"no fee");
    chia_bytes.push(0u8);

    let decoded = ErrorMessage::from_bytes(&mut Cursor::new(chia_bytes.as_slice()), v)
        .expect("wire-shaped Error decodes");
    assert_eq!(decoded.code, -13);
    assert_eq!(decoded.message, "no fee");
    assert_eq!(decoded.data, None);
    assert_eq!(
        decoded.to_bytes(v).unwrap(),
        chia_bytes,
        "round-trip is byte-identical"
    );

    // The Some(data) arm: bytes stream as u32 length + raw bytes — Vec<u8>'s wire shape.
    let with_data = ErrorMessage {
        code: 2,
        message: "detail".to_string(),
        data: Some(vec![0xDE, 0xAD]),
    };
    let bytes = with_data.to_bytes(v).unwrap();
    let back = ErrorMessage::from_bytes(&mut Cursor::new(bytes.as_slice()), v).unwrap();
    assert_eq!(back, with_data);
}
