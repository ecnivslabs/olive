#[path = "support/program.rs"]
mod program;
use program::assert_both;

#[test]
fn numeric_keys_obey_language_equality() {
    assert_both(
        r#"enum Shape:
    Circle(int)

fn main():
    print(0.0 == -0.0)
    let d: dict[Any, int] = {0.0: 1}
    d[-0.0] = 2
    print(len(d))
    print(d[0.0])
    print(d[-0.0])
    let i: dict[Any, int] = {1: 5}
    print(i.get(1.0, -1))
    let b: dict[Any, int] = {1: 5}
    print(b.get(True, -1))
    let n: dict[Any, int] = {None: 1}
    print(n.get(0, -1))
    print(n.get(None, -1))
    let xs = [10, 20, 30]
    let i: i32 = 1
    let a: Any = xs
    print(a[i])
    let agg: dict[Any, int] = {[1]: 7}
    print(agg.get([1.0], -1))
    let aggs: set[Any] = {[1]}
    print(aggs.contains([1.0]))
    let e: Any = Circle(5)
    print(e[0])
    let pairs = [(1, 2), (3, 4)]
    let comp: dict[(int, int), int] = {k: k[0] + k[1] for k in pairs}
    print(comp.get((1, 2), -1))
    print(len(comp))
"#,
        "True\n1\n2\n2\n5\n5\n-1\n1\n20\n7\nTrue\n5\n3\n2\n",
    );
}
