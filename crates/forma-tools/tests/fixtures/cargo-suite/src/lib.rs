//! Test fixture with an intentional arithmetic defect. Not product code.
pub fn after_discount(subtotal: i32, discount: i32) -> i32 {
    subtotal + discount
}

#[cfg(test)]
mod checks {
    #[test]
    fn same_name() {
        assert_eq!(super::after_discount(10, 0), 10);
    }

    #[test]
    #[ignore = "explicitly skipped fixture"]
    fn ignored_case() {
        panic!("this case stays skipped");
    }
}
