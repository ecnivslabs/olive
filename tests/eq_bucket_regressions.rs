#[path = "support/program.rs"]
mod program;
use program::assert_both;

#[test]
fn typed_tuple_set_compares_distinct_but_equal_elements() {
    assert_both(
        r#"fn main():
    let a: set[(int, int)] = {(1, 2), (3, 4)}
    let x = 1
    let y = 2
    let z = 3
    let w = 4
    let b: set[(int, int)] = {(x, y), (z, w)}
    print(a == b)
"#,
        "True\n",
    );
}

#[test]
fn typed_tuple_dict_compares_distinct_but_equal_keys() {
    assert_both(
        r#"fn main():
    let a: dict[(int, int), int] = {(1, 2): 7, (3, 4): 9}
    let x = 1
    let y = 2
    let z = 3
    let w = 4
    let b: dict[(int, int), int] = {(x, y): 7, (z, w): 9}
    print(a == b)
"#,
        "True\n",
    );
}
