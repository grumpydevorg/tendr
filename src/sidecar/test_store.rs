//! Debug builds only: a recording store a test can stall at storage's
//! slowest point, so it holds a run's recording open however fast the
//! machine, with no timing race. Release builds do not compile it.

use std::io::{self, Write};

use crate::recorder::{SegmentFile, SegmentStore};

/// The file named by this variable is waited for (bounded: see
/// `super::gate_bound`) before each sync of a segment, which ends the
/// recording's close. Tests pair it with `TENDR_TEST_RECORDING_CLOSE_TIMEOUT_MS`,
/// so the recorder does not give up on the stalled sync first.
const SYNC_GATE: &str = "TENDR_TEST_RECORDING_SYNC_GATE";

/// A store whose segments sync only once [`SYNC_GATE`]'s file exists, if the
/// variable is set.
pub(super) struct GatedStore<S>(pub(super) S);

impl<S: SegmentStore> SegmentStore for GatedStore<S> {
    fn publish(&mut self, index: u32, header: &[u8]) -> io::Result<Box<dyn SegmentFile>> {
        Ok(Box::new(GatedFile(self.0.publish(index, header)?)))
    }
}

struct GatedFile(Box<dyn SegmentFile>);

impl Write for GatedFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

impl SegmentFile for GatedFile {
    fn sync(&mut self) -> io::Result<()> {
        super::wait_for_gate_file(SYNC_GATE);
        self.0.sync()
    }

    fn truncate(&mut self, len: u64) -> io::Result<()> {
        self.0.truncate(len)
    }
}
