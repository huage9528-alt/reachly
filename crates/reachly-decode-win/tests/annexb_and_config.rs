//! 解码 crate 的纯逻辑测试：Annex-B 切分与后端选择。
//!
//! 这些测试不碰 Media Foundation，也不碰 GPU：解码器创建、真实解码在
//! `tests/real_decode.rs` 里以 `#[ignore]` 标注（需要 D3D11 设备与解码 MFT）。

use reachly_decode_win::annexb::{
    NAL_TYPE_IDR, NAL_TYPE_PPS, NAL_TYPE_SPS, nal_unit_type, split_annex_b, validate_access_unit,
};
use reachly_decode_win::{
    DecodeError, DecoderBackend, DecoderCapabilities, DecoderConfig, reported_backend,
    select_backend,
};

#[test]
fn splits_two_start_codes() {
    // 四字节起始码与三字节起始码混用：载荷里不能混进起始码的零字节。
    let data = [
        0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0x00, 0x0A, 0x00, 0x00, 0x01, 0x68, 0xCE, 0x3C,
    ];
    let nals = split_annex_b(&data).expect("a stream with start codes must split");
    assert_eq!(nals.len(), 2);
    assert_eq!(nals[0], [0x67, 0x42, 0x00, 0x0A]);
    assert_eq!(nals[1], [0x68, 0xCE, 0x3C]);
}

#[test]
fn rejects_empty_unit() {
    assert!(matches!(
        split_annex_b(&[]),
        Err(DecodeError::EmptyAccessUnit)
    ));
    assert!(matches!(
        validate_access_unit(&[]),
        Err(DecodeError::EmptyAccessUnit)
    ));
}

#[test]
fn rejects_bytes_without_a_start_code() {
    // 传输层理论上只交出 Annex-B，但解码器不能信任网络来的字节（AGENTS.md §9）。
    let data = [0x67, 0x42, 0x00, 0x1E];
    assert!(matches!(split_annex_b(&data), Err(DecodeError::NoNalUnits)));
    assert!(matches!(
        validate_access_unit(&data),
        Err(DecodeError::NoNalUnits)
    ));
}

#[test]
fn keeps_zero_runs_inside_a_nal_intact() {
    // `00 00 02` 不是起始码，必须留在载荷里；三字节起始码之后的全部字节都属于该 NAL。
    let data = [0x00, 0x00, 0x01, 0x65, 0x00, 0x00, 0x02, 0xFF];
    let nals = split_annex_b(&data).expect("one nal unit");
    assert_eq!(nals.len(), 1);
    assert_eq!(nals[0], [0x65, 0x00, 0x00, 0x02, 0xFF]);
}

#[test]
fn splits_an_access_unit_with_sps_pps_and_slice() {
    // 一帧 IDR 的典型 AU：SPS + PPS + IDR slice，全部在一个 &[u8] 里。
    let data = [
        0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x1F, 0x00, 0x00, 0x00, 0x01, 0x68, 0xEB, 0x00,
        0x00, 0x00, 0x01, 0x65, 0x88, 0x84,
    ];
    let nals = split_annex_b(&data).expect("an idr access unit");
    assert_eq!(nals.len(), 3);
    assert_eq!(nal_unit_type(nals[0]), Some(NAL_TYPE_SPS));
    assert_eq!(nal_unit_type(nals[1]), Some(NAL_TYPE_PPS));
    assert_eq!(nal_unit_type(nals[2]), Some(NAL_TYPE_IDR));
    validate_access_unit(&data).expect("a well formed access unit is accepted");
}

#[test]
fn reports_nal_unit_types_from_the_nal_header() {
    // H.264 7.4.1：NAL 头低 5 位是 nal_unit_type。
    assert_eq!(nal_unit_type(&[0x67, 0x00]), Some(NAL_TYPE_SPS));
    assert_eq!(nal_unit_type(&[0x68, 0x00]), Some(NAL_TYPE_PPS));
    assert_eq!(nal_unit_type(&[0x65, 0x00]), Some(NAL_TYPE_IDR));
    assert_eq!(nal_unit_type(&[0x41, 0x00]), Some(1));
    assert_eq!(nal_unit_type(&[]), None);
}

#[test]
fn picks_hardware_when_available() {
    let capabilities = DecoderCapabilities {
        hardware_available: true,
        software_available: true,
    };
    let config = DecoderConfig {
        prefer_hardware: true,
    };
    assert_eq!(
        select_backend(capabilities, config).expect("a decoder is available"),
        DecoderBackend::Hardware
    );
}

#[test]
fn falls_back_to_software_and_flags_it() {
    // 机器上没有硬解：必须显式选择软解，并把 Software 随帧上报（降级路径）。
    let capabilities = DecoderCapabilities {
        hardware_available: false,
        software_available: true,
    };
    let backend = select_backend(capabilities, DecoderConfig::default())
        .expect("the software decoder is still usable");
    assert_eq!(backend, DecoderBackend::Software);
    assert_eq!(backend.as_str(), "software");
}

#[test]
fn software_preference_is_respected_when_hardware_exists() {
    let capabilities = DecoderCapabilities {
        hardware_available: true,
        software_available: true,
    };
    let config = DecoderConfig {
        prefer_hardware: false,
    };
    assert_eq!(
        select_backend(capabilities, config).expect("both backends exist"),
        DecoderBackend::Software
    );
}

#[test]
fn prefers_the_only_backend_that_exists() {
    // 明确要求软解、但机器上只有硬解：仍用硬解，而不是拒绝服务。
    let only_hardware = DecoderCapabilities {
        hardware_available: true,
        software_available: false,
    };
    let config = DecoderConfig {
        prefer_hardware: false,
    };
    assert_eq!(
        select_backend(only_hardware, config).expect("hardware is available"),
        DecoderBackend::Hardware
    );

    // 明确要求硬解、但机器上只有软解：降级为软解，并由调用方上报。
    let only_software = DecoderCapabilities {
        hardware_available: false,
        software_available: true,
    };
    assert_eq!(
        select_backend(only_software, DecoderConfig::default()).expect("software is available"),
        DecoderBackend::Software
    );
}

#[test]
fn reports_no_decoder_when_nothing_is_available() {
    let capabilities = DecoderCapabilities {
        hardware_available: false,
        software_available: false,
    };
    assert!(matches!(
        select_backend(capabilities, DecoderConfig::default()),
        Err(DecodeError::NoDecoder { .. })
    ));
}

#[test]
fn cpu_upload_is_reported_as_software() {
    // 硬解 MFT 却产出系统内存 buffer 时，这一帧必然经历 GPU→CPU→GPU，属于降级。
    assert_eq!(
        reported_backend(DecoderBackend::Hardware, true),
        DecoderBackend::Hardware
    );
    assert_eq!(
        reported_backend(DecoderBackend::Hardware, false),
        DecoderBackend::Software
    );
    assert_eq!(
        reported_backend(DecoderBackend::Software, true),
        DecoderBackend::Software
    );
    assert_eq!(
        reported_backend(DecoderBackend::Software, false),
        DecoderBackend::Software
    );
}

#[test]
fn decoder_config_defaults_to_preferring_hardware() {
    assert!(DecoderConfig::default().prefer_hardware);
}
