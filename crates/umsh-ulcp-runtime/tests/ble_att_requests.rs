//! The BLE host stack the firmware links refuses an ATT request it cannot
//! read.

#![cfg(feature = "ble-host")]

use trouble_host::att::Att;

/// Every ATT request and command opcode, at every length up to one past
/// its longest fixed fields.
#[test]
fn a_short_att_request_is_refused_not_a_panic() {
    let opcodes = [
        0x02, // Exchange MTU
        0x04, // Find Information
        0x06, // Find By Type Value
        0x08, // Read By Type
        0x0A, // Read
        0x0C, // Read Blob
        0x0E, // Read Multiple
        0x10, // Read By Group Type
        0x12, // Write
        0x16, // Prepare Write
        0x18, // Execute Write
        0x52, // Write Command
    ];
    for opcode in opcodes {
        for len in 0..=21 {
            let mut packet = [0u8; 22];
            packet[0] = opcode;
            let _ = Att::decode(&packet[..1 + len]);
        }
    }
    assert!(Att::decode(&[]).is_err());
}

/// An error response without its code.
#[test]
fn a_short_error_response_is_refused_not_a_panic() {
    assert!(Att::decode(&[0x01, 0x0A, 0x01, 0x00]).is_err());
}
