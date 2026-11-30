#[path = "support/program.rs"]
mod program;
use program::assert_both;

#[test]
fn cancelled_suspended_capture_drops_exactly_once() {
    assert_both(
        r#"import aio

struct Loud:
    s: str

impl Loud:
    fn __drop__(self):
        print("drop " + self.s)

async fn delayed() -> int:
    __olive_time_sleep(0.1)
    return 7

async fn hold(x: Loud, gate: aio.Chan[int]) -> int:
    gate.send(1)
    let v = await delayed()
    return v

async fn canceller(f: Future[int], gate: aio.Chan[int]) -> int:
    gate.recv()
    aio.cancel(f)
    return 0

fn main():
    let gate = aio.chan[int]()
    if gate == 0:
        print("nochan")
        return
    let f = hold(Loud("payload"), gate)
    let c = canceller(f, gate)
    let r = await aio.gather([f, c])
    print(r)
    aio.free_future(f)
    print("done")
"#,
        "[0, 0]\ndone\ndrop payload\n",
    );
}
