//! A pinned reproduction of REL8-4219: a WAL segment whose unsynced pages
//! reached the disk out of order does not reopen.
//!
//! The image: two appends, nothing synced, the later write persisted and the
//! earlier one reading as zeros (`Persistence::OutOfOrder`; a file system may
//! write the pages of one file back out of order, and the lazyfs power-off
//! rig of the follower lane does). The segment then holds a zero frame header
//! followed by data. The open tolerates a zero header only when the zeros run
//! to the end of the file (ADR-1011), so today it refuses with
//! "invalid WAL payload length 0".
//!
//! This test asserts that refusal. The day the open recovers such an image,
//! the test goes red on purpose, naming the ticket: turn it into a regression
//! test that asserts the recovered prefix (the zeroed commit lost, no commit
//! shown that was not written), as the Jepsen follower lane's pin does for
//! its own known defect.

use std::collections::BTreeMap;
use std::sync::Arc;

use relate_core::Value;
use relate_executor::RedoOp;
use relate_storage::{MemoryVfs, Vfs, Wal};
use relate_test_support::crash_vfs::{
    crash_image, materialize_memory, CrashPolicy, CrashVfs, EntryDurability, Persistence, VfsEvent,
};
use relate_test_support::remediation::{assert_block, block};

const TICKET: &str = "REL8-4219";
const TODAYS_REFUSAL: &str = "invalid WAL payload length 0";

/// The block a red pin ends with.
fn pin_block() -> String {
    block(
        "WAL out-of-order pin",
        "a store whose unsynced pages reached the disk out of order must reopen: \
         the open recovers the longest valid prefix, never refuses (ADR-1011, INV-DUR-1)",
        "when the open now recovers the image, replace this pin with a regression test that \
         asserts the recovered prefix (the zeroed commit is lost, no commit appears that was \
         not written) and delete the pin; when the refusal text changed, update TODAYS_REFUSAL \
         only if the failure is still this defect",
        "the open refuses an image of a different shape, or recovers a state that holds a commit \
         the log never made durable: that is a new correctness finding, file a ticket and tell \
         the human driver; never loosen the pin to pass",
    )
}

/// The pin's verdict on what the open of the image answered: `Err` the
/// message of a red pin.
fn verdict(open: Result<(), String>) -> Result<(), String> {
    match open {
        Err(text) if text.contains(TODAYS_REFUSAL) => Ok(()),
        Err(text) => Err(format!(
            "{TICKET}: the open refused the image with a different error: {text}{}",
            pin_block()
        )),
        Ok(()) => Err(format!(
            "{TICKET} no longer reproduces: turn this into a regression test{}",
            pin_block()
        )),
    }
}

fn node(id: i64) -> RedoOp {
    RedoOp::create_node(
        id,
        vec!["Person".into()],
        BTreeMap::from([("name".into(), Value::String(format!("n{id}").into()))]),
    )
}

/// The out-of-order image of two unsynced appends: the last write persisted,
/// every earlier unsynced write zeroed.
fn out_of_order_image() -> relate_test_support::crash_vfs::CrashImage {
    let vfs = CrashVfs::over(Arc::new(MemoryVfs::new()), true);
    let mut wal = Wal::open(Arc::<CrashVfs>::clone(&vfs), "wal", 0).expect("open");
    let settled = vfs.trace().len();
    wal.append_record(1, &[node(1)]).expect("first append");
    wal.append_record(2, &[node(2)]).expect("second append");
    let trace = vfs.trace();
    let last_write = trace
        .iter()
        .rposition(|event| matches!(event, VfsEvent::Write { .. }))
        .expect("the appends wrote");
    assert!(
        last_write >= settled,
        "the last write is one of the unsynced appends"
    );
    let policy = CrashPolicy::pessimistic(EntryDurability::FileSyncPersists);
    crash_image(
        &trace,
        trace.len(),
        &Persistence::OutOfOrder { write: last_write },
        &policy,
    )
    .expect("an out-of-order image of two unsynced appends")
}

#[test]
fn the_out_of_order_segment_is_refused_today() {
    let image = out_of_order_image();
    let reopened: Arc<dyn Vfs> = materialize_memory(&image).expect("materialize");
    let open = Wal::open(reopened, "wal", 0)
        .map(|_| ())
        .map_err(|e| e.to_string());
    if let Err(red) = verdict(open) {
        panic!("{red}");
    }
}

#[test]
fn a_recovering_open_turns_the_pin_red_with_the_ticket_and_a_block() {
    let red = verdict(Ok(())).expect_err("an open that recovers the image reds the pin");
    assert!(
        red.contains(&format!(
            "{TICKET} no longer reproduces: turn this into a regression test"
        )),
        "{red}"
    );
    assert_block(&red);
}

#[test]
fn a_different_refusal_is_red_too_and_names_the_text() {
    let red = verdict(Err("WAL checksum mismatch".to_string()))
        .expect_err("another refusal is a different defect");
    assert!(red.contains("WAL checksum mismatch"), "{red}");
    assert_block(&red);
}

#[test]
fn todays_refusal_is_the_pin_holding() {
    verdict(Err(format!(
        "storage error: {TODAYS_REFUSAL} in 00000001.log"
    )))
    .expect("holds");
}
