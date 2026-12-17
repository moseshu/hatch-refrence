use super::*;

#[test]
fn names_round_trip() {
    for w in Workload::ALL {
        assert_eq!(Workload::parse(w.as_str()), Some(w));
    }
    assert_eq!(Workload::parse("nope"), None);
}
