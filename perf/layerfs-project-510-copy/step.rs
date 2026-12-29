//! Exercise the SQLite transfer's step codec on an actual Write frame.
use layerfs_store::backend::sqlite::step_request::{StepFrame, StoreStep};

fn main() {
    let fixture = std::env::var("COPY_INPUT").unwrap();
    let bytes = std::fs::read(&fixture).unwrap();
    let write = StepFrame::on("s", StoreStep::Write { offset: 35, bytes });
    #[cfg(before)]
    let result = StepFrame::decode(&write.encode()).unwrap();
    #[cfg(not(before))]
    let result = StepFrame::decode_owned(write.into_encoded()).unwrap();
    assert_eq!(result.store, "s");
    let bytes = std::fs::read(&fixture).unwrap();
    assert_eq!(result.step, StoreStep::Write { offset: 35, bytes });
}
