use reachly_encode_win::annexb::split_nal_units;

#[test]
fn splits_four_byte_start_codes() {
    let data = [
        0x00, 0x00, 0x00, 0x01, 0x67, 0xAA, 0x00, 0x00, 0x00, 0x01, 0x68, 0xBB,
    ];
    let nals = split_nal_units(&data);
    assert_eq!(nals.len(), 2);
    assert_eq!(nals[0][0], 0x67);
    assert_eq!(nals[1][0], 0x68);
}

#[test]
fn splits_three_byte_start_codes() {
    let data = [0x00, 0x00, 0x01, 0x65, 0xCC, 0x00, 0x00, 0x01, 0x41, 0xDD];
    let nals = split_nal_units(&data);
    assert_eq!(nals.len(), 2);
    assert_eq!(nals[0][0], 0x65);
    assert_eq!(nals[1][0], 0x41);
}

#[test]
fn empty_input_yields_no_units() {
    assert!(split_nal_units(&[]).is_empty());
}

#[test]
fn payload_with_inner_zero_runs_is_not_split() {
    let data = [0x00, 0x00, 0x01, 0x65, 0x00, 0x00, 0x02, 0xFF];
    let nals = split_nal_units(&data);
    assert_eq!(nals.len(), 1, "0x00 0x00 0x02 is not a start code");
    // 起始码占 3 字节，剩下的 5 字节全是该 NAL 的负载（含 NAL header 0x65 与内部零字节）。
    assert_eq!(nals[0].len(), 5);
}
