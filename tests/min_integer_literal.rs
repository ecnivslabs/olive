#[path = "support/program.rs"]
mod program;
use program::assert_both;

#[test]
fn decimal_min_integer_literal() {
    assert_both(
        r#"fn main():
    let m = -9223372036854775808
    print(m)
    print(m + 1)
"#,
        "-9223372036854775808\n-9223372036854775807\n",
    );
}

#[test]
fn min_integer_literal_power_keeps_unary_precedence() {
    assert_both(
        r#"fn main():
    print(-9223372036854775808 ** 0)
"#,
        "-1\n",
    );
}

#[test]
fn radix_and_separated_min_integer_literals() {
    assert_both(
        r#"fn main():
    print(-9_223_372_036_854_775_808)
    print(-0x8000000000000000)
    print(-0o1000000000000000000000)
    print(-0b1000000000000000000000000000000000000000000000000000000000000000)
"#,
        "-9223372036854775808\n-9223372036854775808\n-9223372036854775808\n-9223372036854775808\n",
    );
}
