mod checks {
    #[test]
    fn same_name() {
        assert_eq!(forma_price_fixture::after_discount(120, 20), 100);
    }

    #[test]
    fn independent_case() {
        assert_eq!(forma_price_fixture::after_discount(0, 0), 0);
    }
}
