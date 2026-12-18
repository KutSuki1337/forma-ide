//! Small, real Rust test target, compiled and run by the supervisor E2E.
fn subtotal(unit_price: u32, quantity: u32) -> Option<u32> {
    unit_price.checked_mul(quantity)
}

#[test]
fn three_items() {
    assert_eq!(subtotal(19, 3), Some(57));
}

#[test]
fn overflow_is_reported() {
    assert_eq!(subtotal(u32::MAX, 2), None);
}
