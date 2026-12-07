use super::*;

#[test]
fn output_regions_allow_empty_and_adjacent_but_never_overlap() {
    assert_eq!(disjoint(&[1..5, 5..10, 3..3]), Ok(()));
    assert_eq!(disjoint(&[1..5, 4..10]), Err(HostError::InvalidArgument));
    assert_eq!(disjoint(&[1..10, 3..5]), Err(HostError::InvalidArgument));
}
