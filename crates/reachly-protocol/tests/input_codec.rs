use bytes::BytesMut;
use reachly_protocol::input::{
    Button, CTRL_LABEL, InputError, InputEvent, MAX_EVENT_SIZE, decode, encode,
};

fn encode_one(event: &InputEvent) -> Vec<u8> {
    let mut buf = BytesMut::with_capacity(MAX_EVENT_SIZE);
    encode(event, &mut buf);
    buf.to_vec()
}

fn sample_events() -> Vec<InputEvent> {
    let mut events = vec![
        InputEvent::Move { x: 0, y: 0 },
        InputEvent::Move {
            x: 0x1234,
            y: 0xABCD,
        },
        InputEvent::Move {
            x: u16::MAX,
            y: u16::MAX,
        },
        InputEvent::Wheel {
            delta: -120,
            horizontal: false,
        },
        InputEvent::Wheel {
            delta: i16::MIN,
            horizontal: true,
        },
        InputEvent::Key {
            scancode: 0x1E,
            extended: false,
            down: true,
        },
        InputEvent::Key {
            scancode: 0x48,
            extended: true,
            down: false,
        },
        InputEvent::ReleaseAll,
        InputEvent::SelectDisplay { index: 0 },
        InputEvent::SelectDisplay { index: 1 },
        InputEvent::SelectDisplay { index: u8::MAX },
        InputEvent::RequestKeyframe,
        InputEvent::DisplayList {
            active: 0,
            count: 1,
        },
        InputEvent::DisplayList {
            active: 1,
            count: 3,
        },
        InputEvent::DisplayList {
            active: u8::MAX,
            count: u8::MAX,
        },
    ];
    for button in [
        Button::Left,
        Button::Right,
        Button::Middle,
        Button::X1,
        Button::X2,
    ] {
        events.push(InputEvent::Button { button, down: true });
        events.push(InputEvent::Button {
            button,
            down: false,
        });
    }
    events
}

#[test]
fn every_variant_round_trips() {
    for event in sample_events() {
        let bytes = encode_one(&event);
        assert_eq!(decode(&bytes), Ok(event), "round trip failed for {event:?}");
    }
}

#[test]
fn move_uses_the_full_u16_coordinate_range() {
    for (x, y) in [
        (0, 0),
        (1, 1),
        (255, 256),
        (0x1234, 0xABCD),
        (65_534, 0),
        (0, 65_534),
        (u16::MAX, u16::MAX),
    ] {
        let event = InputEvent::Move { x, y };
        let bytes = encode_one(&event);
        assert_eq!(bytes.len(), 5, "Move must be 5 bytes");
        assert_eq!(decode(&bytes), Ok(event));
    }
}

#[test]
fn wheel_round_trips_across_the_i16_range() {
    for delta in [i16::MIN, -32_767, -120, -1, 0, 1, 120, i16::MAX] {
        for horizontal in [false, true] {
            let event = InputEvent::Wheel { delta, horizontal };
            let bytes = encode_one(&event);
            assert_eq!(bytes.len(), 4, "Wheel must be 4 bytes");
            assert_eq!(decode(&bytes), Ok(event));
        }
    }
}

#[test]
fn key_round_trips_with_all_modifier_combinations() {
    for scancode in [0, 0x1E, 0x48, u16::MAX] {
        for extended in [false, true] {
            for down in [false, true] {
                let event = InputEvent::Key {
                    scancode,
                    extended,
                    down,
                };
                let bytes = encode_one(&event);
                assert_eq!(bytes.len(), 5, "Key must be 5 bytes");
                assert_eq!(decode(&bytes), Ok(event));
            }
        }
    }
}

#[test]
fn wire_layout_is_fixed_size_little_endian() {
    assert_eq!(
        encode_one(&InputEvent::Move {
            x: 0x1234,
            y: 0xABCD,
        }),
        vec![1, 0x34, 0x12, 0xCD, 0xAB]
    );
    assert_eq!(
        encode_one(&InputEvent::Button {
            button: Button::Left,
            down: true,
        }),
        vec![2, 0, 1]
    );
    assert_eq!(
        encode_one(&InputEvent::Button {
            button: Button::X2,
            down: false,
        }),
        vec![2, 4, 0]
    );
    assert_eq!(
        encode_one(&InputEvent::Wheel {
            delta: -2,
            horizontal: true,
        }),
        vec![3, 0xFE, 0xFF, 1]
    );
    assert_eq!(
        encode_one(&InputEvent::Key {
            scancode: 0x48,
            extended: true,
            down: false,
        }),
        vec![4, 0x48, 0x00, 0x01, 0x00]
    );
    assert_eq!(encode_one(&InputEvent::ReleaseAll), vec![5]);
    assert_eq!(
        encode_one(&InputEvent::SelectDisplay { index: 2 }),
        vec![6, 2]
    );
    assert_eq!(encode_one(&InputEvent::RequestKeyframe), vec![7]);
    assert_eq!(
        encode_one(&InputEvent::DisplayList {
            active: 0,
            count: 2,
        }),
        vec![8, 0, 2]
    );
}

#[test]
fn control_records_have_their_own_fixed_sizes() {
    for (event, expected) in [
        (InputEvent::SelectDisplay { index: 3 }, vec![6u8, 3]),
        (InputEvent::RequestKeyframe, vec![7]),
        (
            InputEvent::DisplayList {
                active: 2,
                count: 4,
            },
            vec![8, 2, 4],
        ),
    ] {
        let bytes = encode_one(&event);
        assert_eq!(bytes, expected, "wire layout for {event:?}");
        assert_eq!(bytes.len(), expected.len(), "record size for {event:?}");
        assert_eq!(decode(&bytes), Ok(event), "round trip for {event:?}");
    }
}

#[test]
fn select_display_accepts_any_index_and_leaves_clamping_to_the_caller() {
    // The protocol only carries a u8 index; whether it is inside the monitor
    // list is decided by the agent, which owns the list (brief: out-of-range
    // indices are accepted here and clamped upstream).
    for index in [0, 1, 2, 7, u8::MAX] {
        let event = InputEvent::SelectDisplay { index };
        let bytes = encode_one(&event);
        assert_eq!(bytes, vec![6, index], "SelectDisplay wire layout");
        assert_eq!(decode(&bytes), Ok(event));
    }
    assert_eq!(decode(&[6, 9]), Ok(InputEvent::SelectDisplay { index: 9 }));
}

#[test]
fn display_list_round_trips_across_the_u8_range() {
    for (active, count) in [(0, 1), (1, 2), (2, 3), (0, u8::MAX), (255, 255)] {
        let event = InputEvent::DisplayList { active, count };
        let bytes = encode_one(&event);
        assert_eq!(bytes, vec![8, active, count], "DisplayList wire layout");
        assert_eq!(decode(&bytes), Ok(event));
    }
}

#[test]
fn is_control_truth_table() {
    assert!(!InputEvent::Move { x: 0, y: 0 }.is_control());
    assert!(
        !InputEvent::Button {
            button: Button::Left,
            down: true,
        }
        .is_control()
    );
    assert!(
        !InputEvent::Wheel {
            delta: -120,
            horizontal: false,
        }
        .is_control()
    );
    assert!(
        !InputEvent::Key {
            scancode: 0x1E,
            extended: false,
            down: true,
        }
        .is_control()
    );
    assert!(!InputEvent::ReleaseAll.is_control());

    assert!(InputEvent::SelectDisplay { index: 0 }.is_control());
    assert!(InputEvent::RequestKeyframe.is_control());
    assert!(
        InputEvent::DisplayList {
            active: 1,
            count: 2,
        }
        .is_control()
    );

    // The truth table must match the wire: only kinds >= 6 are control records.
    for event in sample_events() {
        let kind = encode_one(&event)[0];
        assert_eq!(
            event.is_control(),
            kind >= 6,
            "is_control for {event:?} (kind {kind})"
        );
    }
}

#[test]
fn key_booleans_are_one_byte_each() {
    for extended in [false, true] {
        for down in [false, true] {
            let event = InputEvent::Key {
                scancode: 0x1E,
                extended,
                down,
            };
            let bytes = encode_one(&event);
            assert_eq!(bytes[3], u8::from(extended));
            assert_eq!(bytes[4], u8::from(down));
            assert_eq!(decode(&bytes), Ok(event));
        }
    }
}

#[test]
fn nonzero_boolean_bytes_decode_as_true() {
    assert_eq!(
        decode(&[4, 0x48, 0x00, 0x02, 0x03]),
        Ok(InputEvent::Key {
            scancode: 0x48,
            extended: true,
            down: true,
        })
    );
    assert_eq!(
        decode(&[3, 0x01, 0x00, 0xFE]),
        Ok(InputEvent::Wheel {
            delta: 1,
            horizontal: true,
        })
    );
    assert_eq!(
        decode(&[2, 0, 2]),
        Ok(InputEvent::Button {
            button: Button::Left,
            down: true,
        })
    );
}

#[test]
fn release_all_is_a_single_kind_byte() {
    let bytes = encode_one(&InputEvent::ReleaseAll);
    assert_eq!(bytes, vec![5]);
    assert_eq!(decode(&bytes), Ok(InputEvent::ReleaseAll));
    assert_eq!(
        decode(&[5, 0]),
        Err(InputError::TrailingBytes {
            kind: 5,
            expected: 1,
            got: 2,
        })
    );
}

#[test]
fn rejects_empty_frame() {
    assert_eq!(decode(&[]), Err(InputError::EmptyFrame));
}

#[test]
fn rejects_unknown_kind_before_checking_length() {
    for kind in [0u8, 9, 0x7F, 0xFF] {
        assert_eq!(decode(&[kind]), Err(InputError::UnknownKind(kind)));
        assert_eq!(
            decode(&[kind, 0, 0, 0, 0, 0]),
            Err(InputError::UnknownKind(kind))
        );
    }
}

#[test]
fn rejects_unknown_button_id() {
    assert_eq!(decode(&[2, 5, 1]), Err(InputError::UnknownButton(5)));
    assert_eq!(decode(&[2, 0xFF, 0]), Err(InputError::UnknownButton(0xFF)));
    assert_eq!(
        decode(&[2, 5]),
        Err(InputError::Truncated {
            kind: 2,
            expected: 3,
            got: 2,
        }),
        "length is validated before the button id"
    );
}

#[test]
fn rejects_every_truncated_prefix() {
    for event in sample_events() {
        let full = encode_one(&event);
        for len in 1..full.len() {
            match decode(&full[..len]) {
                Err(InputError::Truncated {
                    kind,
                    expected,
                    got,
                }) => {
                    assert_eq!(kind, full[0]);
                    assert_eq!(expected, full.len());
                    assert_eq!(got, len);
                }
                other => panic!(
                    "kind {} truncated to {len} bytes decoded as {other:?}",
                    full[0]
                ),
            }
        }
    }
}

#[test]
fn rejects_trailing_bytes() {
    for event in sample_events() {
        let mut frame = encode_one(&event);
        let record_len = frame.len();
        frame.push(0);
        match decode(&frame) {
            Err(InputError::TrailingBytes {
                kind,
                expected,
                got,
            }) => {
                assert_eq!(kind, frame[0]);
                assert_eq!(expected, record_len);
                assert_eq!(got, record_len + 1);
            }
            other => panic!(
                "kind {} with one trailing byte decoded as {other:?}",
                frame[0]
            ),
        }
    }
}

#[test]
fn encode_replaces_previous_buffer_contents() {
    let mut buf = BytesMut::with_capacity(MAX_EVENT_SIZE);
    encode(&InputEvent::Move { x: 1, y: 2 }, &mut buf);
    encode(&InputEvent::ReleaseAll, &mut buf);
    assert_eq!(buf.as_ref(), &[5u8]);
    assert_eq!(decode(&buf), Ok(InputEvent::ReleaseAll));
}

#[test]
fn max_event_size_covers_every_record() {
    for event in sample_events() {
        let len = encode_one(&event).len();
        assert!(
            len <= MAX_EVENT_SIZE,
            "{event:?} encodes to {len} bytes, MAX_EVENT_SIZE is {MAX_EVENT_SIZE}"
        );
    }
    assert_eq!(MAX_EVENT_SIZE, 6);
}

#[test]
fn ctrl_label_is_stable() {
    assert_eq!(CTRL_LABEL, "ctrl");
}
