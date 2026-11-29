#[path = "support/program.rs"]
mod program;
use program::assert_both;

#[test]
fn quoted_braces_and_colons_inside_fstring_fields() {
    assert_both(
        r#"fn main():
    print(f"{ '}' }")
    print(f"{ 'a:b' }")
    print(f"{ 'it\'s' }")
    print(f"{ 'it\'s' :>10 }")
    print(f"\x5c'")
    print(f"\x5c\x5c")
    print(f"{ \"a\" }")
    print(f"{ \"a\" + \"b\" }")
    print(f'''{ 'a\'b' }''')
    print(f"""{ "a\"b" }""")
"#,
        "}\na:b\nit's\n      it's\n\\'\n\\\\\na\nab\na'b\na\"b\n",
    );
}
