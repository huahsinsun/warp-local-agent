use super::UserInput;

#[test]
fn sensitive_input_keeps_its_value_out_of_debug_logs() {
    let fixture = "fixture-secret-credential";
    let input = UserInput::<&str>::new_with_sensitivity(fixture, true);

    assert!(!format!("{input:?}").contains(fixture));
    assert_eq!(input.into_inner(), fixture);
}
