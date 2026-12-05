use handle_table::{has_rights, replacement_rights, SAME_RIGHTS};

#[test]
fn a_subset_is_granted() {
    assert_eq!(replacement_rights(0b111, 0b100), Some(0b100));
    assert_eq!(replacement_rights(0b111, 0b1000), None);
    assert_eq!(replacement_rights(0b111, SAME_RIGHTS), Some(0b111));
    assert!(has_rights(0b111, 0b100));
    assert!(!has_rights(0b011, 0b100));
}
