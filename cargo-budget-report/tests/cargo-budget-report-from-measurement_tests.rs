//! Tests for issue #1218: pin `BaselineEntry::from_measurement` boundary and
//! representative non-boundary behaviour.

#[path = "../src/compare.rs"]
mod compare;

use compare::{BaselineEntry, Measurement};

#[test]
fn from_measurement_zero_boundary_preserves_fields() {
    let entry = BaselineEntry::from_measurement(Measurement::zero());
    assert_eq!(entry.cpu_instructions, 0);
    assert_eq!(entry.read_bytes, 0);
    assert_eq!(entry.write_bytes, 0);
}

#[test]
fn from_measurement_representative_input_preserves_fields() {
    let m = Measurement {
        cpu_instructions: 12_345,
        read_bytes: 678,
        write_bytes: 910,
    };
    let entry = BaselineEntry::from_measurement(m);
    assert_eq!(entry.cpu_instructions, m.cpu_instructions);
    assert_eq!(entry.read_bytes, m.read_bytes);
    assert_eq!(entry.write_bytes, m.write_bytes);
}
