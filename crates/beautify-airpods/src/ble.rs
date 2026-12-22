//! Apple BLE Continuity (`CompanyId = 0x004C`, DataType `0x07`) Proximity Pairing decoder.
//!
//! Pure-Rust parser with zero WinRT/Win32 dependencies so all byte offsets,
//! L/R flip bits, charging bitmasks, and model lookups are unit-tested cleanly.

use beautify_core::model::{AirPodsModel, AirPodsPodState};

/// Apple Bluetooth SIG Company Identifier (`0x004C`).
pub const APPLE_COMPANY_ID: u16 = 0x004C;

/// Apple Continuity Proximity Pairing message type (`0x07`).
pub const CONTINUITY_PROXIMITY_PAIRING: u8 = 0x07;

/// Minimum length of the Proximity Pairing message body (after type+len, or 27 total bytes).
const MIN_PROXIMITY_LEN: usize = 25;

/// Decoded AirPods / Beats telemetry from a single Apple `0x004C` BLE packet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BleContinuityPacket {
    pub model: AirPodsModel,
    pub left: AirPodsPodState,
    pub right: AirPodsPodState,
    pub case: AirPodsPodState,
    pub lid_open_count: u8,
    pub lid_raw_status: u8,
    pub color_code: u8,
    pub rssi: i16,
}

impl BleContinuityPacket {
    /// Apple Continuity `0x07` byte 8 bit 3 (`0x08`): `0` = lid open, `1` = lid closed.
    pub const fn is_lid_closed(&self) -> bool {
        (self.lid_open_count & 0x08) != 0
    }

    /// Low 3-bit rolling lid-open counter (`msg[8] & 0x07`), independent of
    /// upper status/firmware nibble bits and the bit-3 lid-closed flag.
    pub const fn lid_counter(&self) -> u8 {
        self.lid_open_count & 0x07
    }
}

/// Map Apple Continuity big-endian 2-byte model code (`[msg[3], msg[4]]`) to [`AirPodsModel`].
pub const fn model_from_continuity_id(id: u16) -> Option<AirPodsModel> {
    match id {
        0x0220 => Some(AirPodsModel::AirPods1),
        0x0F20 => Some(AirPodsModel::AirPods2),
        0x1320 => Some(AirPodsModel::AirPods3),
        0x1920 => Some(AirPodsModel::AirPods4),
        0x1B20 => Some(AirPodsModel::AirPods4Anc),
        0x0E20 => Some(AirPodsModel::AirPodsPro1),
        0x1420 => Some(AirPodsModel::AirPodsPro2),
        0x2420 => Some(AirPodsModel::AirPodsPro2UsbC),
        0x2720 => Some(AirPodsModel::AirPodsPro3),
        0x0A20 => Some(AirPodsModel::AirPodsMax),
        0x1F20 => Some(AirPodsModel::AirPodsMaxUsbC),
        0x1220 => Some(AirPodsModel::BeatsFitPro),
        0x0B20 => Some(AirPodsModel::PowerbeatsPro),
        _ => None,
    }
}

/// Map Apple Bluetooth USB Product ID (e.g. `0x2014` for AirPods Pro 2) to [`AirPodsModel`].
pub const fn model_from_usb_pid(pid: u16) -> Option<AirPodsModel> {
    model_from_continuity_id(pid.swap_bytes())
}

/// Guess [`AirPodsModel`] from Windows Bluetooth friendly device name or PnP PID.
pub fn infer_model_from_name(name: &str) -> Option<AirPodsModel> {
    let lower = name.to_ascii_lowercase();
    if lower.contains("airpods max") {
        return Some(AirPodsModel::AirPodsMax);
    }
    if lower.contains("airpods pro") {
        if lower.contains("3") {
            return Some(AirPodsModel::AirPodsPro3);
        }
        if lower.contains("2") {
            return Some(AirPodsModel::AirPodsPro2);
        }
        return Some(AirPodsModel::AirPodsPro1);
    }
    if lower.contains("airpods 4") {
        return Some(if lower.contains("anc") || lower.contains("降噪") {
            AirPodsModel::AirPods4Anc
        } else {
            AirPodsModel::AirPods4
        });
    }
    if lower.contains("airpods 3") {
        return Some(AirPodsModel::AirPods3);
    }
    if lower.contains("airpods") {
        return Some(AirPodsModel::AirPods2);
    }
    if lower.contains("beats fit pro") {
        return Some(AirPodsModel::BeatsFitPro);
    }
    if lower.contains("powerbeats pro") {
        return Some(AirPodsModel::PowerbeatsPro);
    }
    None
}

fn decode_nibble_battery(nibble: u8) -> Option<u8> {
    match nibble & 0x0F {
        0..=10 => Some((nibble & 0x0F) * 10),
        _ => None,
    }
}

/// Decode Apple manufacturer-specific BLE data payload (bytes *after* `0x004C` CompanyId).
///
/// Walks Continuity TLV frames until it finds a valid `0x07` Proximity Pairing packet
/// of at least 27 bytes (2-byte TLV header + 25-byte body).
pub fn decode_apple_manufacturer_data(data: &[u8], rssi: i16) -> Option<BleContinuityPacket> {
    let mut offset = 0usize;
    while offset + 2 <= data.len() {
        let msg_type = data[offset];
        let msg_len = data[offset + 1] as usize;
        let record_end = offset.checked_add(2)?.checked_add(msg_len)?;
        if record_end > data.len() {
            break;
        }
        if msg_type == CONTINUITY_PROXIMITY_PAIRING && msg_len >= MIN_PROXIMITY_LEN {
            let msg = &data[offset..record_end];
            if let Some(decoded) = decode_proximity_pairing(msg, rssi) {
                return Some(decoded);
            }
        }
        offset = record_end;
    }
    None
}

fn decode_proximity_pairing(msg: &[u8], rssi: i16) -> Option<BleContinuityPacket> {
    // Only decode Paired/Status subtype (`msg[2] == 0x01`); pairing-mode (`0x00`) uses a different byte layout.
    if msg.len() < 27 || msg[0] != CONTINUITY_PROXIMITY_PAIRING || msg[2] != 0x01 {
        return None;
    }
    let model_id = u16::from_be_bytes([msg[3], msg[4]]);
    let model = model_from_continuity_id(model_id)?;

    // Status byte (msg[5]): bit 5 (`0x20`) flips the primary/left vs secondary/right assignment.
    let status = msg[5];
    let flipped = (status & 0x20) == 0;

    // msg[6]: upper nibble & lower nibble encode pod battery levels (`0..=10` * 10%, `0xF` = disconnected).
    let raw_hi = (msg[6] >> 4) & 0x0F;
    let raw_lo = msg[6] & 0x0F;
    let (left_batt_raw, right_batt_raw) = if flipped {
        (raw_hi, raw_lo)
    } else {
        (raw_lo, raw_hi)
    };

    // msg[7]: low nibble is case battery (`0..=10`); upper nibble holds charging bitmask:
    // bit 4 (`0x10`) / bit 5 (`0x20`) charge flags for primary/secondary pods (reversed when flipped),
    // bit 6 (`0x40`) = case charging.
    let case_batt = decode_nibble_battery(msg[7] & 0x0F);
    let flags = (msg[7] >> 4) & 0x0F;
    let (left_charging, right_charging) = if flipped {
        ((flags & 0x02) != 0, (flags & 0x01) != 0)
    } else {
        ((flags & 0x01) != 0, (flags & 0x02) != 0)
    };
    let case_charging = (flags & 0x04) != 0;

    let left_batt = decode_nibble_battery(left_batt_raw);
    let right_batt = decode_nibble_battery(right_batt_raw);

    let left = AirPodsPodState {
        battery: left_batt,
        charging: left_batt.is_some() && left_charging,
    };
    let right = if model.is_over_ear() {
        AirPodsPodState::default()
    } else {
        AirPodsPodState {
            battery: right_batt,
            charging: right_batt.is_some() && right_charging,
        }
    };
    let case = if model.has_case() {
        AirPodsPodState {
            battery: case_batt,
            charging: case_batt.is_some() && case_charging,
        }
    } else {
        AirPodsPodState::default()
    };

    Some(BleContinuityPacket {
        model,
        left,
        right,
        case,
        lid_open_count: msg[8],
        lid_raw_status: status,
        color_code: msg[9],
        rssi,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_packet(
        model_hi: u8,
        model_lo: u8,
        status: u8,
        pods_byte: u8,
        case_charge_byte: u8,
        lid_count: u8,
    ) -> [u8; 27] {
        let mut p = [0u8; 27];
        p[0] = 0x07;
        p[1] = 0x19;
        p[2] = 0x01;
        p[3] = model_hi;
        p[4] = model_lo;
        p[5] = status;
        p[6] = pods_byte;
        p[7] = case_charge_byte;
        p[8] = lid_count;
        p[9] = 0x00;
        p
    }

    #[test]
    fn decodes_airpods_pro2_unflipped_batteries_and_charging() {
        // Unflipped: bit 5 (`0x20`) set => msg[5] = 0x25; lo=8 (80% left), hi=9 (90% right);
        // msg[7] = 0x5A => flags=0x5 (left charging + case charging), case=0xA (100%).
        let pkt = sample_packet(0x14, 0x20, 0x25, 0x98, 0x5A, 0x42);
        let decoded = decode_apple_manufacturer_data(&pkt, -58).expect("valid packet");
        assert_eq!(decoded.model, AirPodsModel::AirPodsPro2);
        assert_eq!(decoded.left.battery, Some(80));
        assert!(decoded.left.charging);
        assert_eq!(decoded.right.battery, Some(90));
        assert!(!decoded.right.charging);
        assert_eq!(decoded.case.battery, Some(100));
        assert!(decoded.case.charging);
        assert_eq!(decoded.lid_open_count, 0x42);
        assert!(!decoded.is_lid_closed());
        assert_eq!(decoded.lid_counter(), 2);
        assert_eq!(decoded.rssi, -58);

        // Bit 3 (`0x08`) marks lid closed while preserving the low 3-bit counter.
        let closed_pkt = sample_packet(0x14, 0x20, 0x25, 0x98, 0x5A, 0x4A);
        let closed = decode_apple_manufacturer_data(&closed_pkt, -58).expect("valid closed packet");
        assert!(closed.is_lid_closed());
        assert_eq!(closed.lid_counter(), 2);
    }

    #[test]
    fn decodes_flipped_pods_and_missing_pod() {
        // Flipped: bit 5 (`0x20`) clear => msg[5] = 0x05; hi=7 (70% left), lo=F (right missing);
        // flags=0x2 => right/flipped-left charging, flags=0x1 => right charging.
        let pkt = sample_packet(0x24, 0x20, 0x05, 0x7F, 0x26, 0x11);
        let decoded = decode_apple_manufacturer_data(&pkt, -64).expect("valid packet");
        assert_eq!(decoded.model, AirPodsModel::AirPodsPro2UsbC);
        assert_eq!(decoded.left.battery, Some(70));
        assert!(decoded.left.charging);
        assert_eq!(decoded.right.battery, None);
        assert!(!decoded.right.charging);
        assert_eq!(decoded.case.battery, Some(60));
        assert!(!decoded.case.charging);
    }

    #[test]
    fn decodes_airpods_max_without_case_or_right_pod() {
        let pkt = sample_packet(0x0A, 0x20, 0x20, 0x08, 0x1A, 0x01);
        let decoded = decode_apple_manufacturer_data(&pkt, -52).expect("valid AirPods Max");
        assert_eq!(decoded.model, AirPodsModel::AirPodsMax);
        assert_eq!(decoded.left.battery, Some(80));
        assert_eq!(decoded.right.battery, None);
        assert_eq!(decoded.case.battery, None);
    }

    #[test]
    fn skips_non_proximity_tlv_before_0x07_packet() {
        let mut buf = vec![0x10, 0x02, 0x0A, 0x1C]; // Nearby Info TLV first
        buf.extend_from_slice(&sample_packet(0x1B, 0x20, 0x20, 0xAA, 0x09, 0x05));
        let decoded = decode_apple_manufacturer_data(&buf, -60).expect("finds second TLV");
        assert_eq!(decoded.model, AirPodsModel::AirPods4Anc);
        assert_eq!(decoded.left.battery, Some(100));
        assert_eq!(decoded.right.battery, Some(100));
        assert_eq!(decoded.case.battery, Some(90));
    }

    #[test]
    fn rejects_short_or_unknown_model_packets() {
        let short = [0x07, 0x19, 0x01, 0x14, 0x20];
        assert!(decode_apple_manufacturer_data(&short, -55).is_none());
        let unknown = sample_packet(0xFF, 0xFF, 0x20, 0xAA, 0x0A, 0x01);
        assert!(decode_apple_manufacturer_data(&unknown, -55).is_none());
        // Empty payload and truncated TLV length bytes must never panic.
        assert!(decode_apple_manufacturer_data(&[], -55).is_none());
        assert!(decode_apple_manufacturer_data(&[0x10, 0xFF, 0x01], -55).is_none());
    }

    #[test]
    fn rejects_out_of_range_nibbles_and_decodes_zero_battery() {
        // 0x0 = 0%, 0xF = unavailable/missing, 0xB..=0xE should not produce >100%
        let pkt = sample_packet(0x14, 0x20, 0x25, 0x0F, 0x00, 0x09);
        let decoded = decode_apple_manufacturer_data(&pkt, -61).expect("valid packet");
        assert_eq!(decoded.left.battery, None);
        assert_eq!(decoded.right.battery, Some(0));
        assert_eq!(decoded.case.battery, Some(0));
    }

    #[test]
    fn rejects_pairing_mode_subtype_with_incompatible_layout() {
        let mut pkt = sample_packet(0x14, 0x20, 0x25, 0x88, 0x0A, 0x03);
        pkt[2] = 0x00;
        assert!(decode_apple_manufacturer_data(&pkt, -55).is_none());
    }
}
