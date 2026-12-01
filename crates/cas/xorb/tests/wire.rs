use covalence_cas_xorb::{CompressionScheme, XorbBuilder, XorbObject, bg4_regroup, bg4_split};
use covalence_lib_data::Bytes;

fn from_hex(text: &str) -> Bytes {
    let hex: String = text.split_whitespace().collect();
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
        .collect::<Vec<_>>()
        .into()
}

#[test]
fn upstream_v1_golden_vectors() {
    // Generated with the xet-core-structures 1.8.1 serializer.
    let cases = [
        (
            include_str!("literal.hex"),
            b"Xorb v1".to_vec(),
            CompressionScheme::None,
        ),
        (
            include_str!("lz4.hex"),
            vec![42; 101],
            CompressionScheme::Lz4,
        ),
        (
            include_str!("bg4.hex"),
            [0, 3, 4, 255].into_iter().cycle().take(103).collect(),
            CompressionScheme::ByteGrouping4Lz4,
        ),
    ];
    let mut combined = Vec::new();
    for (fixture, original, scheme) in cases {
        let wire = from_hex(fixture);
        assert_eq!(wire[4], scheme as u8);
        let reader = XorbObject::parse(wire.clone()).unwrap();
        assert_eq!(
            reader.reader().decompress_chunk(0).unwrap().as_ref(),
            original
        );
        let mut builder = XorbBuilder::new(scheme);
        assert_eq!(builder.push_chunk(&original).unwrap(), Some(0));
        assert_eq!(builder.finish().chunk_stream(), wire);
        combined.extend_from_slice(&original);
    }
    let wire = from_hex(include_str!("indexed.hex"));
    let indexed = XorbObject::parse(wire).unwrap();
    assert_eq!(indexed.reader().chunk_count(), 3);
    assert_eq!(
        indexed.reader().read_chunk_range(0..3).unwrap().as_ref(),
        combined
    );
}

#[test]
fn byte_grouping_assigns_each_tail_byte_to_its_lane() {
    assert_eq!(bg4_split(&[0, 1, 2, 3, 4, 5, 6]), [0, 4, 1, 5, 2, 6, 3]);
    for len in 0..32 {
        let data: Vec<_> = (0..len).collect();
        assert_eq!(bg4_regroup(&bg4_split(&data)), data);
    }
}
