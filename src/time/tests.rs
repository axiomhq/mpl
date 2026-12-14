use super::*;
use proptest::prelude::*;
use test_case::test_case;

#[test]
fn test_timestamp_add() {
    let t1 = Timestamp::from(10);
    let t2 = Timestamp::from(5);
    let result = t1 + t2;
    assert_eq!(result, Timestamp::from(15));
}

#[test]
fn test_timestamp_sub() {
    let t1 = Timestamp::from(10);
    let t2 = Timestamp::from(5);
    let result = t1 - t2;
    assert_eq!(result, Span::secs(5));
}

#[test]
fn test_timestamp_mul() {
    let t = Timestamp::from(10);
    let result = t * Resolution::secs(2).expect("2 is zero");
    assert_eq!(result, Timestamp::from(20));
}

#[test]
fn test_timestamp_add_assign_span() {
    let mut t = Timestamp::from(10);
    t += Span::secs(5);
    assert_eq!(t, Timestamp::from(15));
}

#[test]
fn test_timestamp_add_assign_u32() {
    let mut t = Timestamp::from(10);
    t += 5;
    assert_eq!(t, Timestamp::from(15));
}

#[test]
fn test_align_down() {
    let t = Timestamp::from(10);
    let result = t.align_down(Resolution::secs(3).expect("3 is zero"));
    assert_eq!(result, Timestamp::from(9));
}

#[test]
fn test_align_up() {
    let t = Timestamp::from(10);
    let result = t.align_up(Resolution::secs(3).expect("3 is zero"));
    assert_eq!(result, Timestamp::from(12));
}

#[test_case("already aligned", 6, 3, 6)]
#[test_case("other > self", 3, 5, 5)]
#[test_case("align up", 11, 4, 12)]
#[test_case("million", 1_230_978, 10, 1_230_980)]
fn align_up_to(
    name: &str,
    res: u64,
    align_up_to: u64,
    expected: u64,
) -> Result<(), Box<dyn std::error::Error>> {
    let expected = Resolution::secs(expected)?;
    let res = Resolution::secs(res)?;
    let align_up_to = Resolution::secs(align_up_to)?;

    assert_eq!(expected, res.align_up_to(align_up_to), "{name}");
    Ok(())
}

#[test]
fn test_timestamp_saturating_sub() {
    assert_eq!(
        Timestamp::from(10).saturating_sub(Timestamp::from(5)),
        Span::secs(5)
    );
    assert_eq!(
        Timestamp::from(5).saturating_sub(Timestamp::from(10)),
        Span::secs(0)
    );
}

#[test]
fn test_timestamp_add_sub_span() {
    assert_eq!(Timestamp::from(10) + Span::secs(5), Timestamp::from(15));
    assert_eq!(Timestamp::from(10) - Span::secs(5), Timestamp::from(5));
}

#[test]
fn test_span_and_resolution() -> Result<(), Box<dyn std::error::Error>> {
    let res = Resolution::secs(10)?;
    assert_eq!(Span::secs(25) / res, 2);
    assert_eq!(Span::secs(25) % res, Span::secs(5));
    assert_eq!(Span::secs(10), res);
    assert!(Span::secs(9) < res);
    assert!(Span::secs(30).is_multiple_of(res));
    assert!(!Span::secs(25).is_multiple_of(res));
    Ok(())
}

#[test]
fn test_span_as_idx() {
    assert_eq!(Span::secs(7).as_idx().ok(), Some(7));
    assert!(Span::secs(u64::from(u32::MAX) + 1).as_idx().is_err());
}

#[test]
fn test_resolution_from_span() {
    assert_eq!(
        Resolution::try_from(Span::secs(10)).ok(),
        Resolution::secs(10).ok()
    );
    assert!(Resolution::try_from(Span::secs(0)).is_err());
}

#[test]
fn test_timerange_from_span_saturates() {
    let range = Timerange::new_from_span(Timestamp(u64::MAX - 1), Span::secs(5));
    assert_eq!(range.end(), Timestamp::MAX);
}

#[test]
fn test_timerange_last_timestamp() -> Result<(), Box<dyn std::error::Error>> {
    let range = Timerange::new(Timestamp(10), Timestamp(15))?;
    assert_eq!(range.last_timestamp(), Some(Timestamp(14)));
    let empty = Timerange::new(Timestamp(10), Timestamp(10))?;
    assert_eq!(empty.last_timestamp(), None);
    Ok(())
}

#[test]
fn test_timerange_touching_ranges_do_not_intersect() -> Result<(), Box<dyn std::error::Error>> {
    let a = Timerange::new(Timestamp(10), Timestamp(15))?;
    let b = Timerange::new(Timestamp(15), Timestamp(20))?;
    assert_eq!(a.intersection(b), None);
    Ok(())
}

#[test]
fn test_timerange_div_span() -> Result<(), Box<dyn std::error::Error>> {
    let range = Timerange::new(Timestamp(0), Timestamp(100))?;
    assert_eq!(range / Span::secs(10), Resolution::secs(10)?);
    // a span longer than the range gives the smallest resolution
    assert_eq!(range / Span::secs(200), Resolution::default());
    Ok(())
}

fn timerange(min_span: u64) -> impl Strategy<Value = Timerange> {
    (0..u64::MAX / 2, min_span..u64::MAX / 2)
        .prop_map(|(start, span)| Timerange::new_from_span(Timestamp(start), Span::secs(span)))
}

proptest! {
    // a range built from a span measures that span
    #[test]
    fn test_new_from_span_measures_its_span(start in 0..u64::MAX / 2, span in 0..u64::MAX / 2) {
        let range = Timerange::new_from_span(Timestamp(start), Span::secs(span));
        prop_assert_eq!(range.span(), Span::secs(span));
    }

    // the union spans both ranges, so it contains each of them
    #[test]
    fn test_union_contains_both(a in timerange(0), b in timerange(0)) {
        let union = a.union(b);
        prop_assert!(union.contains(a) && union.contains(b));
    }

    // non-empty ranges share a part exactly when they overlap, and it lies in both
    #[test]
    fn test_intersection_lies_in_both(a in timerange(1), b in timerange(1)) {
        let intersection = a.intersection(b);
        prop_assert_eq!(intersection.is_some(), a.is_overlapping(&b));
        if let Some(shared) = intersection {
            prop_assert!(a.contains(shared) && b.contains(shared));
        }
    }

    // the last timestamp lies in the range, one second before its end
    #[test]
    fn test_last_timestamp_is_in_the_range(range in timerange(0)) {
        if let Some(last) = range.last_timestamp() {
            prop_assert!(range.start() <= last && last < range.end());
            prop_assert_eq!(last + Span::secs(1), range.end());
        } else {
            prop_assert_eq!(range.start(), range.end());
        }
    }

    // whole resolutions plus the remainder give back the span
    #[test]
    fn test_span_div_rem_resolution(span in any::<u32>(), res in 1..u32::MAX) {
        let res = Resolution::secs(u64::from(res)).expect("res is not zero");
        let span = Span::secs(u64::from(span));
        prop_assert_eq!(
            (span / res) * res.as_u64() + (span % res).as_secs(),
            span.as_secs()
        );
    }
}
